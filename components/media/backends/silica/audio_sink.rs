/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::warn;
use servo_media_audio::block::{Chunk, FRAMES_PER_BLOCK};
use servo_media_audio::render_thread::{AudioRenderThreadMsg, SinkEosCallback};
use servo_media_audio::sink::{AudioSink, AudioSinkError};
use servo_media_streams::MediaSocket;
use silica_native::{
    CapHandle, ObjectType, OwnedObject, WaitMode, rights, signal_notification, wait_notification,
};

use crate::mixer::Playback;

const RING_BITS: u8 = 16;
const PERIODS_AHEAD: u32 = 3;

enum Outlet {
    Mixer(Playback),
    Nowhere {
        rate: f64,
        since: Instant,
        frames: u64,
    },
}

impl Outlet {
    fn queued(&self) -> u32 {
        match self {
            Self::Mixer(mixer) => mixer.queued_frames(),
            Self::Nowhere {
                rate,
                since,
                frames,
            } => {
                let heard = since.elapsed().as_secs_f64() * rate;
                frames.saturating_sub(heard as u64) as u32
            },
        }
    }

    fn enough(&self) -> u32 {
        match self {
            Self::Mixer(mixer) => mixer.period_frames() * PERIODS_AHEAD,
            Self::Nowhere { rate, .. } => (rate / 20.) as u32,
        }
    }
}

pub struct SilicaAudioSink {
    outlet: Mutex<Option<Outlet>>,
    playing: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    bell: Mutex<Option<CapHandle>>,
    on_output: Mutex<Option<SinkEosCallback>>,
}

impl SilicaAudioSink {
    pub fn new() -> Self {
        Self {
            outlet: Mutex::default(),
            playing: Arc::default(),
            closed: Arc::default(),
            bell: Mutex::default(),
            on_output: Mutex::default(),
        }
    }

    fn set_playing(&self, playing: bool) {
        self.playing.store(playing, Ordering::Release);
        match &mut *self.outlet.lock().unwrap() {
            Some(Outlet::Mixer(mixer)) => mixer.set_signals(playing),
            Some(Outlet::Nowhere { since, frames, .. }) => {
                (*since, *frames) = (Instant::now(), 0);
            },
            None => {},
        }
        self.ring();
    }

    fn ring(&self) {
        if let Some(bell) = &*self.bell.lock().unwrap() {
            signal_notification(bell.slot());
        }
    }
}

impl AudioSink for SilicaAudioSink {
    fn init(
        &self,
        sample_rate: f32,
        graph: Sender<AudioRenderThreadMsg>,
    ) -> Result<(), AudioSinkError> {
        let failed = || AudioSinkError::Backend("No memory for an audio stream".into());
        let events = OwnedObject::new(ObjectType::Notification, 0).ok_or_else(failed)?;
        let bell = events.derive(rights::WRITE, 1).ok_or_else(failed)?;
        let mixer = Playback::open("Servo", sample_rate as u32, RING_BITS, &events);
        if mixer.is_none() {
            warn!("There is nothing to play sound on");
        }
        let timed = mixer.is_none();
        *self.outlet.lock().unwrap() = Some(match mixer {
            Some(mixer) => Outlet::Mixer(mixer),
            None => Outlet::Nowhere {
                rate: f64::from(sample_rate),
                since: Instant::now(),
                frames: 0,
            },
        });
        *self.bell.lock().unwrap() = Some(bell);

        let (playing, closed) = (self.playing.clone(), self.closed.clone());
        std::thread::Builder::new()
            .name("AudioSink".into())
            .spawn(move || {
                loop {
                    let wait = if timed && playing.load(Ordering::Acquire) {
                        WaitMode::TimeoutNs(Duration::from_millis(10).as_nanos() as u64)
                    } else {
                        WaitMode::Forever
                    };
                    wait_notification(events.slot(), wait);
                    if closed.load(Ordering::Acquire) ||
                        graph.send(AudioRenderThreadMsg::SinkNeedData).is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|error| AudioSinkError::Backend(error.to_string()))?;
        Ok(())
    }

    fn init_stream(
        &self,
        _channels: u8,
        _sample_rate: f32,
        _socket: Box<dyn MediaSocket>,
    ) -> Result<(), AudioSinkError> {
        Err(AudioSinkError::Backend(
            "An audio graph has no media stream output".into(),
        ))
    }

    fn play(&self) -> Result<(), AudioSinkError> {
        self.set_playing(true);
        Ok(())
    }

    fn stop(&self) -> Result<(), AudioSinkError> {
        self.set_playing(false);
        Ok(())
    }

    fn has_enough_data(&self) -> bool {
        self.outlet
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|outlet| outlet.queued() >= outlet.enough())
    }

    fn push_data(&self, chunk: Chunk) -> Result<(), AudioSinkError> {
        let Some(block) = chunk.blocks.first() else {
            return Ok(());
        };
        let frames = FRAMES_PER_BLOCK.0 as usize;
        let mut samples = vec![0.; frames * 2];
        let channels = block.chan_count();
        if channels > 0 && !block.is_silence() {
            for side in 0..2 {
                let data = block.data_chan(side.min(channels - 1));
                for (frame, sample) in samples.chunks_exact_mut(2).zip(data) {
                    frame[side as usize] = *sample;
                }
            }
        }
        match self.outlet.lock().unwrap().as_mut() {
            Some(Outlet::Mixer(mixer)) => {
                if mixer.write(&samples) < frames {
                    return Err(AudioSinkError::BufferPushFailed);
                }
            },
            Some(Outlet::Nowhere { frames: written, .. }) => *written += frames as u64,
            None => return Err(AudioSinkError::BufferPushFailed),
        }
        if let Some(callback) = &*self.on_output.lock().unwrap() {
            callback(Box::new(samples));
        }
        Ok(())
    }

    fn set_eos_callback(&self, callback: SinkEosCallback) {
        *self.on_output.lock().unwrap() = Some(callback);
    }
}

impl Drop for SilicaAudioSink {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.ring();
    }
}
