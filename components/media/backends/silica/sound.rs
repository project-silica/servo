/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use media_ring::{AudioRing, OUTPUT_SAMPLE_RATE_HZ, TimeStretch};
use servo_media_player::audio::AudioRenderer;
use silica_native::OwnedObject;

use crate::mixer::Playback;
use crate::player::real_time;

const FRAMES_PER_SECOND: f64 = OUTPUT_SAMPLE_RATE_HZ as f64;
const RING_BITS: u8 = 17;
const QUEUE: u32 = OUTPUT_SAMPLE_RATE_HZ / 5;
const IN_TIME_US: f64 = 20_000.;
const GAP_US: f64 = 40_000.;
const GRAPH_LEAD_US: f64 = 50_000.;
const HEARD_RATES: RangeInclusive<f64> = 0.25..=4.;
const PIECE: usize = 1024;

enum Outlet {
    Mixer(Playback),
    Graph(Arc<Mutex<dyn AudioRenderer>>),
    Nowhere,
}

fn us(frames: usize) -> f64 {
    frames as f64 * 1e6 / FRAMES_PER_SECOND
}

pub(crate) struct Sound {
    outlet: Outlet,
    stretch: TimeStretch,
    pending: VecDeque<f32>,
    written: VecDeque<f32>,
    given: u64,
    marks: VecDeque<(u64, f64)>,
    taken_to_us: f64,
    latency: u32,
    pcm: Vec<i16>,
}

impl Sound {
    pub(crate) fn new(
        graph: Option<Arc<Mutex<dyn AudioRenderer>>>,
        wake: &OwnedObject,
    ) -> Self {
        let outlet = match graph {
            Some(graph) => Outlet::Graph(graph),
            None => Playback::open("Servo", OUTPUT_SAMPLE_RATE_HZ, RING_BITS, wake)
                .map_or(Outlet::Nowhere, Outlet::Mixer),
        };
        Self {
            outlet,
            stretch: TimeStretch::default(),
            pending: VecDeque::new(),
            written: VecDeque::new(),
            given: 0,
            marks: VecDeque::new(),
            taken_to_us: f64::INFINITY,
            latency: 0,
            pcm: vec![0; PIECE * 2],
        }
    }

    fn queued(&self) -> u32 {
        match &self.outlet {
            Outlet::Mixer(mixer) => mixer.queued_frames(),
            _ => 0,
        }
    }

    pub(crate) fn is_silent(&self) -> bool {
        self.pending.is_empty() && self.queued() == 0
    }

    pub(crate) fn position_us(&mut self) -> Option<f64> {
        let queued = self.queued();
        if queued == 0 {
            return None;
        }
        let after = self.pending.len() / 2 + (queued + self.latency) as usize;
        let heard = self.given.saturating_sub(after as u64);
        while self.marks.get(1).is_some_and(|mark| mark.0 <= heard) {
            self.marks.pop_front();
        }
        let (&(from, from_us), &(to, to_us)) = (self.marks.front()?, self.marks.get(1)?);
        let part = heard.checked_sub(from)? as f64 / (to - from) as f64;
        Some(from_us + (to_us - from_us) * part)
    }

    pub(crate) fn end_us(&self) -> f64 {
        if self.taken_to_us.is_finite() {
            self.taken_to_us
        } else {
            0.
        }
    }

    pub(crate) fn finish(&mut self) {
        self.stretch_on(0, 1.);
        self.write();
    }

    fn stretch_on(&mut self, frames: usize, rate: f64) {
        if !HEARD_RATES.contains(&rate) {
            self.stretch.reset();
            return;
        }
        let mut out = Vec::new();
        self.stretch.process(&self.pcm[..frames * 2], rate, &mut out);
        if out.is_empty() {
            return;
        }
        self.given += (out.len() / 2) as u64;
        self.marks
            .push_back((self.given, self.taken_to_us - us(self.stretch.held_frames())));
        self.pending
            .extend(out.iter().map(|&sample| f32::from(sample) / 32768.));
    }

    pub(crate) fn play(
        &mut self,
        ring: &AudioRing,
        now_us: f64,
        rate: f64,
    ) -> (bool, Option<Duration>) {
        let mut took = false;
        let after = |media_us: f64| Some(real_time(media_us, rate));
        loop {
            self.write();
            if !self.pending.is_empty() {
                break;
            }
            let queued = self.queued();
            if queued >= QUEUE {
                break;
            }
            if ring.readable_frames() == 0 {
                return (took, None);
            }
            let next_us = ring.next_pts_us() as f64;
            let lead_us = match &self.outlet {
                Outlet::Graph(_) => GRAPH_LEAD_US,
                _ => IN_TIME_US,
            };
            if queued == 0 {
                if next_us > now_us + lead_us {
                    return (took, after(next_us - now_us - lead_us));
                }
                let late = (now_us - next_us) * FRAMES_PER_SECOND / 1e6;
                if now_us - next_us > IN_TIME_US {
                    let skip = (late as usize).min(PIECE);
                    took |= ring.read_stereo_i16(&mut self.pcm[..skip * 2]) > 0;
                    self.stretch.reset();
                    continue;
                }
            } else if (next_us - self.taken_to_us).abs() > GAP_US {
                return (took, after(us(queued as usize) * rate));
            }
            if queued == 0 {
                self.marks.clear();
                let held_us = us(self.stretch.held_frames());
                self.marks.push_back((self.given, next_us - held_us));
            }
            let frames = ring.read_stereo_i16(&mut self.pcm);
            took = true;
            self.taken_to_us = next_us + us(frames);
            self.stretch_on(frames, rate);
        }
        let spare = self.queued().saturating_sub(QUEUE / 2) as usize;
        (took, Some(Duration::from_secs_f64(us(spare) / 1e6)))
    }

    fn write(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        match &mut self.outlet {
            Outlet::Mixer(mixer) => {
                let written = mixer.write(self.pending.make_contiguous()) * 2;
                self.written.extend(self.pending.drain(..written));
                let kept = QUEUE as usize * 2 * 2;
                let surplus = self.written.len().saturating_sub(kept);
                self.written.drain(..surplus);
            },
            Outlet::Graph(graph) => {
                let mut graph = graph.lock().unwrap();
                for channel in 0..2 {
                    let samples: Vec<f32> = self
                        .pending
                        .iter()
                        .skip(channel)
                        .step_by(2)
                        .copied()
                        .collect();
                    graph.render(Box::new(samples), channel as u32);
                }
                self.pending.clear();
            },
            Outlet::Nowhere => self.pending.clear(),
        }
    }

    pub(crate) fn measure(&mut self) -> bool {
        if let Outlet::Mixer(mixer) = &mut self.outlet {
            let Some(latency) = mixer.latency_frames() else {
                return false;
            };
            self.latency = latency;
        }
        true
    }

    pub(crate) fn pause(&mut self) {
        if let Outlet::Mixer(mixer) = &self.outlet {
            let back = (mixer.take_back() as usize * 2).min(self.written.len());
            let at = self.written.len() - back;
            for sample in self.written.drain(at..).rev() {
                self.pending.push_front(sample);
            }
        }
    }

    pub(crate) fn flush(&mut self) {
        self.pause();
        self.given -= (self.pending.len() / 2) as u64;
        self.pending.clear();
        self.marks.clear();
        self.taken_to_us = f64::INFINITY;
        self.written.clear();
        self.stretch.reset();
    }

    pub(crate) fn set_volume(&mut self, volume: f64, muted: bool) {
        if let Outlet::Mixer(mixer) = &mut self.outlet {
            mixer.set_volume(volume, muted);
        }
    }
}
