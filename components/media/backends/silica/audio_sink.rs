/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica WebAudio `AudioSink` (via `audiod` `silica.audio.Mixer` v2)
//! and `AudioDecoder` (`decodeAudioData` via isolated `media-decoder` sandbox).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use log::warn;
use servo_media_audio::block::{Chunk, FRAMES_PER_BLOCK};
use servo_media_audio::decoder::{
    AudioDecoder, AudioDecoderCallbacks, AudioDecoderError, AudioDecoderOptions,
};
use servo_media_audio::render_thread::{AudioRenderThreadMsg, SinkEosCallback};
use servo_media_audio::sink::{AudioSink, AudioSinkError};
use servo_media_streams::MediaSocket;

#[cfg(target_os = "silica")]
use silica_audio::{HEADER_BYTES, OFF_CAPACITY, OFF_READ_POS, OFF_WRITE_POS};
#[cfg(target_os = "silica")]
use silica_native::{
    CapHandle, NativeChannel, ObjectType, OwnedMem, OwnedObject, WaitMode, grant_slot, rights,
    signal_notification, wait_notification,
};
#[cfg(target_os = "silica")]
use silica_pkg::app::SLOT_AUDIO;
#[cfg(target_os = "silica")]
use silica_protocols::audio::mixer::{self, SampleFormat};

#[cfg(target_os = "silica")]
struct ActiveMixerStream {
    client: mixer::Client<NativeChannel, CapHandle>,
    stream_id: u32,
    ring_mem: OwnedMem,
    capacity_frames: u32,
    channels: u32,
    wake_cap: CapHandle,
    _events: OwnedObject,
}

#[cfg(target_os = "silica")]
impl ActiveMixerStream {
    fn open(label: &str, sample_rate_hz: u32, channels: u32) -> Option<Self> {
        let ep = grant_slot(SLOT_AUDIO as u64);
        if ep == 0 {
            return None;
        }
        let ring_mem = OwnedMem::new(16)?; // 64 KiB caller-lent PCM ring
        let events = OwnedObject::new(ObjectType::Notification, 0)?;
        let ring_cap = ring_mem.derive_frame(true)?;
        let events_cap = events.derive(rights::WRITE, 1)?;
        let ch = channels.clamp(1, 2);
        let frame_bytes = (ch as usize) * 4; // F32le
        let cap_frames = ((ring_mem.len() - HEADER_BYTES) / frame_bytes) as u32;
        if cap_frames == 0 {
            return None;
        }
        unsafe {
            let base = ring_mem.as_mut_ptr();
            std::ptr::write_bytes(base, 0, HEADER_BYTES);
            (base.add(OFF_CAPACITY) as *mut u32).write_volatile(cap_frames);
        }

        let mut client = mixer::Client::from(NativeChannel::new(ep));
        let reply = client
            .open_playback_v2(
                label,
                sample_rate_hz.clamp(8_000, 192_000),
                ch,
                SampleFormat::F32le,
                ring_cap,
                events_cap,
            )
            .ok()?;

        Some(Self {
            client,
            stream_id: reply.stream_id,
            ring_mem,
            capacity_frames: cap_frames,
            channels: ch,
            wake_cap: reply.wake,
            _events: events,
        })
    }

    fn buffered_frames(&self) -> u32 {
        unsafe {
            let base = self.ring_mem.as_ptr();
            let w = (base.add(OFF_WRITE_POS) as *const u32).read_volatile();
            let r = (base.add(OFF_READ_POS) as *const u32).read_volatile();
            w.wrapping_sub(r)
        }
    }

    fn write_f32_interleaved(&self, frames: &[f32]) -> usize {
        let ch = self.channels as usize;
        let total_frames = frames.len() / ch;
        if total_frames == 0 {
            return 0;
        }
        let cap = self.capacity_frames as usize;
        unsafe {
            let base = self.ring_mem.as_mut_ptr();
            let w = (base.add(OFF_WRITE_POS) as *const u32).read_volatile();
            let r = (base.add(OFF_READ_POS) as *const u32).read_volatile();
            let used = w.wrapping_sub(r) as usize;
            let free = cap.saturating_sub(used);
            let to_write = total_frames.min(free);
            if to_write == 0 {
                return 0;
            }
            let data = base.add(HEADER_BYTES) as *mut f32;
            for i in 0..to_write {
                let slot = ((w as usize).wrapping_add(i)) % cap;
                for c in 0..ch {
                    data.add(slot * ch + c)
                        .write_volatile(frames[i * ch + c].clamp(-1.0, 1.0));
                }
            }
            std::sync::atomic::fence(Ordering::Release);
            (base.add(OFF_WRITE_POS) as *mut u32).write_volatile(w.wrapping_add(to_write as u32));
            let _ = signal_notification(self.wake_cap.slot());
            to_write
        }
    }
}

#[cfg(target_os = "silica")]
impl Drop for ActiveMixerStream {
    fn drop(&mut self) {
        let _ = self.client.close_stream(self.stream_id);
    }
}

struct SinkInner {
    sample_rate: f32,
    channels: u32,
    render_tx: Option<Sender<AudioRenderThreadMsg>>,
    eos_cb: Option<SinkEosCallback>,
    #[cfg(target_os = "silica")]
    mixer: Option<ActiveMixerStream>,
}

pub struct SilicaAudioSink {
    playing: Arc<AtomicBool>,
    inner: Arc<Mutex<SinkInner>>,
}

impl SilicaAudioSink {
    pub fn new() -> Self {
        Self {
            playing: Arc::new(AtomicBool::new(false)),
            inner: Arc::new(Mutex::new(SinkInner {
                sample_rate: 48_000.0,
                channels: 2,
                render_tx: None,
                eos_cb: None,
                #[cfg(target_os = "silica")]
                mixer: None,
            })),
        }
    }
}

impl AudioSink for SilicaAudioSink {
    fn init(
        &self,
        sample_rate: f32,
        render_thread_channel: Sender<AudioRenderThreadMsg>,
    ) -> Result<(), AudioSinkError> {
        let mut inner = self.inner.lock().unwrap();
        inner.sample_rate = sample_rate;
        inner.channels = 2;
        inner.render_tx = Some(render_thread_channel.clone());
        #[cfg(target_os = "silica")]
        {
            inner.mixer = ActiveMixerStream::open("servo-webaudio", sample_rate as u32, 2);
            if inner.mixer.is_none() {
                warn!("silica audio: audiod capability absent; WebAudio will run silently");
            }
        }

        // Background pump requests blocks from the WebAudio render thread only
        // while `playing` is true (zero idle wakeups when suspended/stopped).
        let playing = self.playing.clone();
        let inner_weak = Arc::downgrade(&self.inner);
        let period_ms = ((FRAMES_PER_BLOCK.0 as f64 / sample_rate.max(8_000.0) as f64) * 1000.0)
            .max(2.0) as u64;
        let _ = std::thread::Builder::new()
            .name("silica-webaudio-pump".into())
            .spawn(move || {
                loop {
                    let Some(inner_arc) = inner_weak.upgrade() else {
                        break;
                    };
                    if !playing.load(Ordering::Acquire) {
                        std::thread::sleep(std::time::Duration::from_millis(16));
                        continue;
                    }
                    let tx = inner_arc.lock().unwrap().render_tx.clone();
                    if let Some(tx) = tx {
                        if tx.send(AudioRenderThreadMsg::SinkNeedData).is_err() {
                            break;
                        }
                    } else {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(period_ms));
                }
            });
        Ok(())
    }

    fn init_stream(
        &self,
        channels: u8,
        sample_rate: f32,
        _socket: Box<dyn MediaSocket>,
    ) -> Result<(), AudioSinkError> {
        let mut inner = self.inner.lock().unwrap();
        inner.sample_rate = sample_rate;
        inner.channels = (channels as u32).clamp(1, 2);
        #[cfg(target_os = "silica")]
        {
            inner.mixer =
                ActiveMixerStream::open("servo-stream", sample_rate as u32, inner.channels);
        }
        Ok(())
    }

    fn play(&self) -> Result<(), AudioSinkError> {
        self.playing.store(true, Ordering::Release);
        if let Some(tx) = self.inner.lock().unwrap().render_tx.clone() {
            let _ = tx.send(AudioRenderThreadMsg::SinkNeedData);
        }
        Ok(())
    }

    fn stop(&self) -> Result<(), AudioSinkError> {
        self.playing.store(false, Ordering::Release);
        Ok(())
    }

    fn has_enough_data(&self) -> bool {
        #[cfg(target_os = "silica")]
        {
            let inner = self.inner.lock().unwrap();
            if let Some(ref mixer) = inner.mixer {
                return mixer.buffered_frames() >= (FRAMES_PER_BLOCK.0 as u32) * 4;
            }
        }
        false
    }

    fn push_data(&self, chunk: Chunk) -> Result<(), AudioSinkError> {
        if chunk.is_empty() {
            return Ok(());
        }
        let inner = self.inner.lock().unwrap();
        let ch = inner.channels as usize;
        let frames_per_block = FRAMES_PER_BLOCK.0 as usize;
        let mut interleaved = Vec::with_capacity(chunk.len() * frames_per_block * ch);
        for block in chunk.blocks {
            let block_ch = block.chan_count() as usize;
            for i in 0..frames_per_block {
                for c in 0..ch {
                    let src_c = if block_ch == 0 {
                        0
                    } else {
                        c.min(block_ch - 1)
                    };
                    let sample = if block_ch == 0 {
                        0.0
                    } else {
                        block.data_chan(src_c as u8)[i]
                    };
                    interleaved.push(sample);
                }
            }
        }

        #[cfg(target_os = "silica")]
        if let Some(ref mixer) = inner.mixer {
            let _ = mixer.write_f32_interleaved(&interleaved);
        }
        if let Some(ref cb) = inner.eos_cb {
            cb(Box::new(interleaved));
        }
        Ok(())
    }

    fn set_eos_callback(&self, callback: SinkEosCallback) {
        self.inner.lock().unwrap().eos_cb = Some(callback);
    }
}

pub struct SilicaAudioDecoder;

impl AudioDecoder for SilicaAudioDecoder {
    fn decode(
        &self,
        data: Vec<u8>,
        callbacks: AudioDecoderCallbacks,
        _options: Option<AudioDecoderOptions>,
    ) {
        if data.is_empty() {
            callbacks.error(AudioDecoderError::InvalidMediaFormat);
            return;
        }
        let _ = std::thread::Builder::new()
            .name("silica-audio-decode".into())
            .spawn(move || {
                match decode_audio_via_sandbox(&data) {
                    Ok((channels, planar)) => {
                        callbacks.ready(channels);
                        for (ch_idx, samples) in planar.into_iter().enumerate() {
                            callbacks.progress(Box::new(samples), ch_idx as u32);
                        }
                        callbacks.eos();
                    },
                    Err(err) => callbacks.error(err),
                }
            });
    }
}

fn decode_audio_via_sandbox(data: &[u8]) -> Result<(u32, Vec<Vec<f32>>), AudioDecoderError> {
    // Fast-path uncompressed RIFF/WAVE PCM without spawning a child.
    if data.len() >= 44 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        if let Some(decoded) = decode_wav_pcm(data) {
            return Ok(decoded);
        }
    }

    #[cfg(target_os = "silica")]
    {
        use media_ring::{AudioRing, BitstreamRing, VideoPool};
        use silica_native::{ChildProc, ChildSpec, NativeGrant};
        use silica_protocols::media::session::{self, Container, PixelFormat};

        let image = crate::player::load_media_decoder_elf()
            .ok_or_else(|| AudioDecoderError::Backend("media-decoder.elf not found".into()))?;
        let ep = OwnedObject::new(ObjectType::Endpoint, 0)
            .ok_or_else(|| AudioDecoderError::Backend("endpoint alloc failed".into()))?;
        let grants = [NativeGrant::lend(ep.slot(), rights::CALL)];
        let spec = ChildSpec {
            image: &image,
            mem_bits: 25, // 32 MiB sandbox budget
            aspace_bits: 19,
            space_bits: 10,
            stack_bits: 18,
            id: 0xA0D1_0001,
            exit_ep: 0,
            fault_ep: 0,
            grants: &grants,
            args: [0; 8],
            options: b"",
        };
        let _child = ChildProc::spawn(&spec)
            .ok_or_else(|| AudioDecoderError::Backend("media-decoder spawn failed".into()))?;

        let bs_mem = OwnedMem::new(18).ok_or(AudioDecoderError::BufferReadFailed)?; // 256 KiB
        let vp_mem = OwnedMem::new(14).ok_or(AudioDecoderError::BufferReadFailed)?; // minimal unused video pool
        let ar_mem = OwnedMem::new(18).ok_or(AudioDecoderError::BufferReadFailed)?; // 256 KiB audio ring
        let wake = OwnedObject::new(ObjectType::Notification, 0)
            .ok_or(AudioDecoderError::StateChangeFailed)?;

        let bs_ring = unsafe { BitstreamRing::init(bs_mem.as_mut_ptr(), bs_mem.len()) }
            .ok_or(AudioDecoderError::BufferReadFailed)?;
        let _vp = unsafe {
            VideoPool::init(vp_mem.as_mut_ptr(), vp_mem.len(), media_ring::PixelFmt::Bgra8888)
        }
        .ok_or(AudioDecoderError::BufferReadFailed)?;
        let ar_ring = unsafe { AudioRing::init(ar_mem.as_mut_ptr(), ar_mem.len()) }
            .ok_or(AudioDecoderError::BufferReadFailed)?;

        let mut client = session::Client::from(NativeChannel::new(ep.slot()));
        client
            .open(
                Container::Auto,
                PixelFormat::Bgra8888,
                16,
                16,
                bs_mem.derive_frame(true).ok_or(AudioDecoderError::BufferReadFailed)?,
                vp_mem.derive_frame(true).ok_or(AudioDecoderError::BufferReadFailed)?,
                ar_mem.derive_frame(true).ok_or(AudioDecoderError::BufferReadFailed)?,
                wake.derive(rights::WRITE, 1).ok_or(AudioDecoderError::StateChangeFailed)?,
            )
            .map_err(|_| AudioDecoderError::InvalidMediaFormat)?;
        let _ = client.set_playing(true);

        let mut off = 0usize;
        let mut left = Vec::new();
        let mut right = Vec::new();
        let mut tmp = [0i16; 4096];

        while off < data.len() {
            let wrote = bs_ring.write(&data[off..]);
            off += wrote;
            let eos = off >= data.len();
            if eos {
                bs_ring.set_eos(true);
            }
            let _ = client.push_data(wrote as u32, eos);
            loop {
                let n = ar_ring.read_stereo_i16(&mut tmp);
                if n == 0 {
                    break;
                }
                for f in 0..n {
                    left.push(tmp[f * 2] as f32 / 32768.0);
                    right.push(tmp[f * 2 + 1] as f32 / 32768.0);
                }
            }
            if wrote == 0 {
                let _ = wait_notification(wake.slot(), WaitMode::TimeoutNs(10_000_000));
            }
        }

        for _ in 0..200 {
            let _ = wait_notification(wake.slot(), WaitMode::TimeoutNs(15_000_000));
            loop {
                let n = ar_ring.read_stereo_i16(&mut tmp);
                if n == 0 {
                    break;
                }
                for f in 0..n {
                    left.push(tmp[f * 2] as f32 / 32768.0);
                    right.push(tmp[f * 2 + 1] as f32 / 32768.0);
                }
            }
            if let Ok(st) = client.poll_status() {
                if st.status.eos {
                    break;
                }
            } else {
                break;
            }
        }
        let _ = client.close();
        if left.is_empty() {
            return Err(AudioDecoderError::InvalidMediaFormat);
        }
        Ok((2, vec![left, right]))
    }

    #[cfg(not(target_os = "silica"))]
    {
        Err(AudioDecoderError::InvalidMediaFormat)
    }
}

fn decode_wav_pcm(data: &[u8]) -> Option<(u32, Vec<Vec<f32>>)> {
    let mut off = 12usize;
    let mut channels = 0u16;
    let mut bits_per_sample = 0u16;
    let mut audio_format = 0u16;
    while off + 8 <= data.len() {
        let id = &data[off..off + 4];
        let size = u32::from_le_bytes(data[off + 4..off + 8].try_into().ok()?) as usize;
        off += 8;
        if off + size > data.len() {
            break;
        }
        if id == b"fmt " && size >= 16 {
            audio_format = u16::from_le_bytes(data[off..off + 2].try_into().ok()?);
            channels = u16::from_le_bytes(data[off + 2..off + 4].try_into().ok()?);
            bits_per_sample = u16::from_le_bytes(data[off + 14..off + 16].try_into().ok()?);
        } else if id == b"data" && channels > 0 {
            let ch = channels as usize;
            let mut planar = vec![Vec::new(); ch];
            if audio_format == 1 && bits_per_sample == 16 {
                let frames = size / (ch * 2);
                for f in 0..frames {
                    for c in 0..ch {
                        let p = off + (f * ch + c) * 2;
                        let s = i16::from_le_bytes([data[p], data[p + 1]]);
                        planar[c].push(s as f32 / 32768.0);
                    }
                }
                return Some((channels as u32, planar));
            } else if audio_format == 3 && bits_per_sample == 32 {
                let frames = size / (ch * 4);
                for f in 0..frames {
                    for c in 0..ch {
                        let p = off + (f * ch + c) * 4;
                        let s = f32::from_le_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]);
                        planar[c].push(s);
                    }
                }
                return Some((channels as u32, planar));
            }
        }
        off += size + (size & 1);
    }
    None
}
