/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Decoded sound on its way out: to the mixer, or to a page's audio graph.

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
/// 340 ms of stereo `f32`.
const RING_BITS: u8 = 17;
/// Fill the mixer's ring up to this many frames when it has less than half.
const QUEUE: u32 = OUTPUT_SAMPLE_RATE_HZ / 5;
/// Sound that starts this little early or late is heard as in time.
const IN_TIME_US: f64 = 20_000.;
/// How far apart the times of two pieces may be that follow each other.
const GAP_US: f64 = 40_000.;
/// How long before its time sound goes to an audio graph.
const GRAPH_LEAD_US: f64 = 50_000.;
/// At other speeds nothing can be understood, and nothing is played.
const HEARD_RATES: RangeInclusive<f64> = 0.25..=4.;
/// Frames taken from the decoder at a time.
const PIECE: usize = 1024;

enum Outlet {
    Mixer(Playback),
    Graph(Arc<Mutex<dyn AudioRenderer>>),
    /// There is nothing to play it on.
    Nowhere,
}

/// The time a number of output frames takes.
fn us(frames: usize) -> f64 {
    frames as f64 * 1e6 / FRAMES_PER_SECOND
}

pub(crate) struct Sound {
    outlet: Outlet,
    stretch: TimeStretch,
    /// Interleaved samples to write next.
    pending: VecDeque<f32>,
    /// The last the mixer was given, to write again if they are taken back.
    written: VecDeque<f32>,
    /// Frames given to `pending` so far.
    given: u64,
    /// Which time in the media is heard at which of those frames, for pieces
    /// not heard yet and the last before them.
    marks: VecDeque<(u64, f64)>,
    /// The time in the media at the end of what was taken from the decoder,
    /// infinite before anything was.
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

    /// Nothing is left to be heard of what was taken from the decoder.
    pub(crate) fn is_silent(&self) -> bool {
        self.pending.is_empty() && self.queued() == 0
    }

    /// The time in the media of what is heard now, if anything is.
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
        // Before the first, what is heard is from before a seek.
        let part = heard.checked_sub(from)? as f64 / (to - from) as f64;
        Some(from_us + (to_us - from_us) * part)
    }

    /// Up to where in the media sound was taken from the decoder.
    pub(crate) fn end_us(&self) -> f64 {
        if self.taken_to_us.is_finite() {
            self.taken_to_us
        } else {
            0.
        }
    }

    /// The decoder gives no more: have all that was taken heard.
    pub(crate) fn finish(&mut self) {
        self.stretch_on(0, 1.);
        self.write();
    }

    /// Put the first `frames` of `pcm` through the stretch.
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

    /// Pass on sound that is due. Returns whether any was taken from `ring`,
    /// and when there is something to do again.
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
                // The decoder tells when there is more.
                return (took, None);
            }
            let next_us = ring.next_pts_us() as f64;
            let lead_us = match &self.outlet {
                Outlet::Graph(_) => GRAPH_LEAD_US,
                _ => IN_TIME_US,
            };
            if queued == 0 {
                // It starts, or starts again: at its time.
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
                // What is written is heard first.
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
        // Until half of it is left.
        let spare = self.queued().saturating_sub(QUEUE / 2) as usize;
        (took, Some(Duration::from_secs_f64(us(spare) / 1e6)))
    }

    /// Write what is pending.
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

    /// Learn how long sound takes from the mixer to the ear. Whether the mixer
    /// is still there.
    pub(crate) fn measure(&mut self) -> bool {
        if let Outlet::Mixer(mixer) = &mut self.outlet {
            let Some(latency) = mixer.latency_frames() else {
                return false;
            };
            self.latency = latency;
        }
        true
    }

    /// Be silent now; [`Self::play`] goes on where this was heard.
    pub(crate) fn pause(&mut self) {
        if let Outlet::Mixer(mixer) = &self.outlet {
            let back = (mixer.take_back() as usize * 2).min(self.written.len());
            let at = self.written.len() - back;
            for sample in self.written.drain(at..).rev() {
                self.pending.push_front(sample);
            }
        }
    }

    /// Be silent, and forget what was not heard.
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
