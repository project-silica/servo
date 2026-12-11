/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Capability-scoped PCM playback over Silica's `audiod` (`silica.audio.Mixer`).
//!
//! Uses `grant_slot(SLOT_AUDIO)` (`SLOT_AUDIO = 2`, Move #4). If the user
//! revokes audio authority in the Capability Shield, `AudiodOutput` gracefully
//! drops PCM frames without crashing or spinning.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use log::warn;
use servo_media_audio::block::{Chunk, FRAMES_PER_BLOCK_USIZE};
use servo_media_audio::render_thread::AudioRenderThreadMsg;
use servo_media_audio::sink::{AudioSink, AudioSinkError};
use servo_media_streams::MediaSocket;
use silica_native::{
    CapHandle, NativeChannel, ObjectType, OwnedMem, OwnedObject, grant_slot, rights,
};
use silica_protocols::audio::mixer;

/// Grant-slot offset assigned by `sessiond` to `silica.audio.Mixer:play`.
const SLOT_AUDIO: u64 = 2;
/// 64 KiB caller-lent PCM ring (`2^16` bytes -> ~16,368 stereo S16LE frames).
const AUDIO_RING_BITS: u8 = 16;
const RING_HEADER_BYTES: usize = 64;
const OFF_WRITE_POS: usize = 0;
const OFF_READ_POS: usize = 4;
const OFF_WAKE_FLAGS: usize = 8;
const OFF_CAPACITY: usize = 12;

/// Live playback stream bound to `audiod` via a caller-lent shared PCM ring.
pub struct AudiodOutput {
    client: mixer::Client<NativeChannel, CapHandle>,
    stream_id: u32,
    ring_mem: OwnedMem,
    _events: OwnedObject,
    capacity_frames: u32,
    channels: u32,
    write_pos: u32,
    revoked: bool,
}

impl AudiodOutput {
    /// Open a playback stream on `grant_slot(SLOT_AUDIO)`. Returns `None` if
    /// audio authority was not granted or `audiod` has no hardware output.
    pub fn open(label: &str) -> Option<Self> {
        let mut ring_mem = OwnedMem::new(AUDIO_RING_BITS)?;
        let events = OwnedObject::new(ObjectType::Notification, 0)?;

        // Initialize header before lending to audiod.
        unsafe {
            core::ptr::write_bytes(ring_mem.as_mut_ptr(), 0, RING_HEADER_BYTES);
        }
        let ring_cap = ring_mem.derive_frame(true)?;
        let events_cap = events.derive(rights::WRITE, 1)?;

        let ch = NativeChannel::new(grant_slot(SLOT_AUDIO));
        let mut client = mixer::Client::<NativeChannel, CapHandle>::from(ch);
        let reply = match client.open_playback(label, ring_cap, events_cap) {
            Ok(r) => r,
            Err(e) => {
                warn!("audiod open_playback failed: {e:?}");
                return None;
            },
        };

        let cap_frames = load_u32(&ring_mem, OFF_CAPACITY);
        let read_pos = load_u32(&ring_mem, OFF_READ_POS);
        store_u32(&mut ring_mem, OFF_WRITE_POS, read_pos);
        store_u32(&mut ring_mem, OFF_WAKE_FLAGS, 0);

        Some(Self {
            client,
            stream_id: reply.stream_id,
            ring_mem,
            _events: events,
            capacity_frames: cap_frames.max(1),
            channels: reply.channels.max(1),
            write_pos: read_pos,
            revoked: false,
        })
    }

    /// Update per-stream volume (`0..=100`) and mute flag on `audiod`.
    pub fn set_volume(&mut self, volume_pct: u32, muted: bool) {
        if self.revoked {
            return;
        }
        if self
            .client
            .set_stream_volume(self.stream_id, volume_pct.min(100), muted)
            .is_err()
        {
            self.revoked = true;
        }
    }

    /// Write interleaved stereo S16LE frames into the shared ring.
    pub fn push_s16_stereo(&mut self, samples: &[i16]) {
        if self.revoked || samples.len() < 2 {
            return;
        }
        let frames_in = (samples.len() / 2) as u32;
        let cap = self.capacity_frames;
        let read_pos = load_u32(&self.ring_mem, OFF_READ_POS);
        let used = self.write_pos.wrapping_sub(read_pos);
        let free = cap.saturating_sub(used);
        let to_write = frames_in.min(free) as usize;
        if to_write == 0 {
            return;
        }

        let frame_bytes = (self.channels as usize) * 2;
        let buf = unsafe {
            core::slice::from_raw_parts_mut(
                self.ring_mem.as_mut_ptr().add(RING_HEADER_BYTES),
                self.ring_mem.len().saturating_sub(RING_HEADER_BYTES),
            )
        };
        let mut wp = (self.write_pos % cap) as usize;
        for f in 0..to_write {
            let l = samples[f * 2];
            let r = samples[f * 2 + 1];
            let off = wp * frame_bytes;
            if off + frame_bytes <= buf.len() {
                if self.channels == 1 {
                    let mono = ((l as i32 + r as i32) / 2) as i16;
                    buf[off..off + 2].copy_from_slice(&mono.to_le_bytes());
                } else {
                    buf[off..off + 2].copy_from_slice(&l.to_le_bytes());
                    buf[off + 2..off + 4].copy_from_slice(&r.to_le_bytes());
                }
            }
            wp += 1;
            if wp == cap as usize {
                wp = 0;
            }
        }
        self.write_pos = self.write_pos.wrapping_add(to_write as u32);
        store_u32(&mut self.ring_mem, OFF_WRITE_POS, self.write_pos);
    }
}

impl Drop for AudiodOutput {
    fn drop(&mut self) {
        if !self.revoked {
            let _ = self.client.close_stream(self.stream_id);
        }
    }
}

fn load_u32(mem: &OwnedMem, off: usize) -> u32 {
    let ptr = unsafe { mem.as_ptr().add(off) as *const AtomicU32 };
    unsafe { (*ptr).load(Ordering::Acquire) }
}

fn store_u32(mem: &mut OwnedMem, off: usize, val: u32) {
    let ptr = unsafe { mem.as_mut_ptr().add(off) as *const AtomicU32 };
    unsafe { (*ptr).store(val, Ordering::Release) }
}

/// WebAudio `AudioSink` backed by Silica's `audiod`.
pub struct SilicaAudioSink {
    output: Arc<Mutex<Option<AudiodOutput>>>,
    playing: AtomicBool,
}

impl SilicaAudioSink {
    pub fn new() -> Self {
        Self {
            output: Arc::new(Mutex::new(None)),
            playing: AtomicBool::new(false),
        }
    }
}

impl AudioSink for SilicaAudioSink {
    fn init(
        &self,
        _sample_rate: f32,
        _render_thread_channel: Sender<AudioRenderThreadMsg>,
    ) -> Result<(), AudioSinkError> {
        let mut guard = self.output.lock().unwrap();
        if guard.is_none() {
            *guard = AudiodOutput::open("Servo WebAudio");
        }
        Ok(())
    }

    fn init_stream(
        &self,
        _channels: u8,
        _sample_rate: f32,
        _socket: Box<dyn MediaSocket>,
    ) -> Result<(), AudioSinkError> {
        Ok(())
    }

    fn play(&self) -> Result<(), AudioSinkError> {
        self.playing.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn stop(&self) -> Result<(), AudioSinkError> {
        self.playing.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn has_enough_data(&self) -> bool {
        false
    }

    fn push_data(&self, chunk: Chunk) -> Result<(), AudioSinkError> {
        if !self.playing.load(Ordering::Relaxed) || chunk.blocks.is_empty() {
            return Ok(());
        }
        let mut guard = self.output.lock().unwrap();
        let Some(out) = guard.as_mut() else {
            return Ok(());
        };
        for block in &chunk.blocks {
            if block.is_silence() {
                continue;
            }
            let chans = block.chan_count();
            let frames = FRAMES_PER_BLOCK_USIZE;
            let mut s16 = Vec::with_capacity(frames * 2);
            if chans >= 2 {
                let left = block.data_chan(0);
                let right = block.data_chan(1);
                let n = frames.min(left.len()).min(right.len());
                for i in 0..n {
                    let l = (left[i].clamp(-1.0, 1.0) * 32767.0) as i16;
                    let r = (right[i].clamp(-1.0, 1.0) * 32767.0) as i16;
                    s16.push(l);
                    s16.push(r);
                }
            } else if chans == 1 {
                let mono = block.data_chan(0);
                let n = frames.min(mono.len());
                for i in 0..n {
                    let s = (mono[i].clamp(-1.0, 1.0) * 32767.0) as i16;
                    s16.push(s);
                    s16.push(s);
                }
            }
            out.push_s16_stereo(&s16);
        }
        Ok(())
    }

    fn set_eos_callback(
        &self,
        _callback: Box<dyn Fn(Box<dyn AsRef<[f32]>>) + Send + Sync + 'static>,
    ) {
    }
}
