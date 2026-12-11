/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Isolated HTML5 `<video>` / `<audio>` player and AVIF decoder backed by
//! `project-silica/media` (`media-decoder` child process over
//! `silica.media.Session` v1).
//!
//! Security model (Move #3 + Move #4):
//! - `media-decoder` is spawned from `/bundle/bin/media-decoder` out of Servo's
//!   own Untyped budget with **zero** network, filesystem, compositor, or audio
//!   capabilities — ONLY its `silica.media.Session` server endpoint.
//! - All bitstream, video, and audio ring memory is allocated by the caller and
//!   lent to the child.
//! - Any codec bug or fault kills only `media-decoder`; the kernel delivers the
//!   fault message to the parent, Untyped memory is reclaimed in O(1), and the
//!   browser continues running.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use log::warn;
use malloc_size_of_derive::MallocSizeOf;
use media_ring::{AudioRing, BitstreamRing, PixelFmt, VideoPool};
use servo_base::generic_channel::GenericCallback;
use servo_media::MediaInstanceError;
use servo_media_player::video::{Buffer, VideoFrame, VideoFrameData, VideoFrameRenderer};
use servo_media_player::{PlaybackState, Player, PlayerError, PlayerEvent, metadata};
use servo_media_streams::registry::MediaStreamId;
use servo_media_traits::MediaInstance;
use silica_native::{
    CapHandle, ChildProc, ChildSpec, NativeChannel, NativeGrant, ObjectType, OwnedMem,
    OwnedObject, WaitMode, rights, wait_notification,
};
use silica_protocols::media::session::{self, Container, PixelFormat};

use crate::audio_sink::AudiodOutput;

const MEDIA_DECODER_PATH: &str = "/bundle/bin/media-decoder";
/// 64 MiB Untyped budget for an isolated `media-decoder` child (holds AV1/VP9/H.264 DPBs).
const DECODER_MEMORY_BITS: u8 = 26;
const DECODER_ASPACE_BITS: u8 = 19;
const DECODER_SPACE_BITS: u8 = 10;
const DECODER_STACK_BITS: u8 = 20;

/// Bitstream ring: 512 KiB (`2^19`).
const BITSTREAM_RING_BITS: u8 = 19;
/// Video pool: 4 MiB (`2^22`), triple-buffered BGRA8888 up to 1280x720.
const VIDEO_POOL_BITS: u8 = 22;
/// Audio ring: 256 KiB (`2^18`), 48 kHz stereo S16LE.
const AUDIO_RING_BITS: u8 = 18;

static NEXT_CHILD_ID: AtomicU64 = AtomicU64::new(1);

/// Video frame wrapper implementing `servo_media_player::video::Buffer`.
#[derive(MallocSizeOf)]
struct BgraFrameBuffer {
    #[conditional_malloc_size_of]
    data: Arc<Vec<u8>>,
}

impl Buffer for BgraFrameBuffer {
    fn to_vec(&self) -> Option<VideoFrameData> {
        Some(VideoFrameData::Raw(self.data.clone()))
    }
}

struct SessionWorker {
    _child: ChildProc,
    _session_ep: OwnedObject,
    _exit_ep: OwnedObject,
    _fault_ep: OwnedObject,
    client: session::Client<NativeChannel, CapHandle>,
    bitstream_mem: OwnedMem,
    bitstream_ring: BitstreamRing,
    video_mem: OwnedMem,
    video_pool: VideoPool,
    audio_mem: OwnedMem,
    audio_ring: AudioRing,
    notify: OwnedObject,
    audio_out: Option<AudiodOutput>,
    last_video_seq: u64,
    frame_scratch: Vec<u8>,
    metadata_sent: bool,
    eos_sent: bool,
}

impl SessionWorker {
    fn spawn(with_audio: bool, max_w: u32, max_h: u32) -> Option<Self> {
        let elf = std::fs::read(MEDIA_DECODER_PATH).ok()?;
        let session_ep = OwnedObject::new(ObjectType::Endpoint, 0)?;
        let exit_ep = OwnedObject::new(ObjectType::Endpoint, 0)?;
        let fault_ep = OwnedObject::new(ObjectType::Endpoint, 0)?;

        // Zero ambient authority: ONLY the media session endpoint at FIRST_GRANT + 0.
        let grants = [NativeGrant::lend(
            session_ep.slot(),
            rights::READ | rights::WRITE | rights::GRANT,
        )];
        let id = NEXT_CHILD_ID.fetch_add(1, Ordering::Relaxed);
        let spec = ChildSpec {
            image: &elf,
            mem_bits: DECODER_MEMORY_BITS,
            aspace_bits: DECODER_ASPACE_BITS,
            space_bits: DECODER_SPACE_BITS,
            stack_bits: DECODER_STACK_BITS,
            id,
            exit_ep: exit_ep.slot(),
            fault_ep: fault_ep.slot(),
            grants: &grants,
            args: [0; 8],
            options: b"name=media-decoder",
        };
        let child = ChildProc::spawn(&spec)?;

        let bitstream_mem = OwnedMem::new(BITSTREAM_RING_BITS)?;
        let video_mem = OwnedMem::new(VIDEO_POOL_BITS)?;
        let audio_mem = OwnedMem::new(AUDIO_RING_BITS)?;
        let notify = OwnedObject::new(ObjectType::Notification, 0)?;

        let bitstream_ring =
            unsafe { BitstreamRing::init(bitstream_mem.as_mut_ptr(), bitstream_mem.len())? };
        let video_pool =
            unsafe { VideoPool::init(video_mem.as_mut_ptr(), video_mem.len(), PixelFmt::Bgra8888)? };
        let audio_ring =
            unsafe { AudioRing::init(audio_mem.as_mut_ptr(), audio_mem.len())? };

        let bs_cap = bitstream_mem.derive_frame(true)?;
        let vp_cap = video_mem.derive_frame(true)?;
        let ar_cap = audio_mem.derive_frame(true)?;
        let nt_cap = notify.derive(rights::WRITE, 1)?;

        let mut client =
            session::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(session_ep.slot()));
        if let Err(e) = client.open(
            Container::Auto,
            PixelFormat::Bgra8888,
            max_w,
            max_h,
            bs_cap,
            vp_cap,
            ar_cap,
            nt_cap,
        ) {
            warn!("media-decoder open failed: {e:?}");
            return None;
        }

        let audio_out = if with_audio {
            AudiodOutput::open("Servo Media")
        } else {
            None
        };

        Some(Self {
            _child: child,
            _session_ep: session_ep,
            _exit_ep: exit_ep,
            _fault_ep: fault_ep,
            client,
            bitstream_mem,
            bitstream_ring,
            video_mem,
            video_pool,
            audio_mem,
            audio_ring,
            notify,
            audio_out,
            last_video_seq: 0,
            frame_scratch: Vec::new(),
            metadata_sent: false,
            eos_sent: false,
        })
    }

    fn drain_outputs(
        &mut self,
        video_renderer: &Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        event_cb: &GenericCallback<PlayerEvent>,
    ) {
        if let Ok(reply) = self.client.poll_status() {
            let st = reply.status;
            if !self.metadata_sent && (st.info.width > 0 || st.info.audio_sample_rate_hz > 0) {
                self.metadata_sent = true;
                let meta = metadata::Metadata {
                    duration: if st.info.duration_us > 0 {
                        Some(std::time::Duration::from_micros(st.info.duration_us))
                    } else {
                        None
                    },
                    width: st.info.width,
                    height: st.info.height,
                    format: String::from("silica-media"),
                    is_seekable: true,
                    audio_tracks: if st.info.audio_sample_rate_hz > 0 {
                        vec![String::from("audio0")]
                    } else {
                        vec![]
                    },
                    video_tracks: if st.info.width > 0 {
                        vec![String::from("video0")]
                    } else {
                        vec![]
                    },
                    is_live: false,
                    title: None,
                };
                let _ = event_cb.send(PlayerEvent::MetadataUpdated(meta));
            }
            if st.eos && !self.eos_sent {
                self.eos_sent = true;
                let _ = event_cb.send(PlayerEvent::EndOfStream);
            }
        }

        // Drain latest decoded BGRA8888 video frame.
        if let Some(meta) = self
            .video_pool
            .read_latest(self.last_video_seq, &mut self.frame_scratch)
        {
            self.last_video_seq = meta.seq;
            if let Some(renderer) = video_renderer {
                let buf = Arc::new(BgraFrameBuffer {
                    data: Arc::new(self.frame_scratch.clone()),
                });
                if let Some(frame) = VideoFrame::new(meta.width as i32, meta.height as i32, buf) {
                    if let Ok(mut r) = renderer.lock() {
                        r.render(frame);
                    }
                    let _ = event_cb.send(PlayerEvent::VideoFrameUpdated);
                }
            }
            let _ = event_cb.send(PlayerEvent::PositionChanged(meta.pts_us as f64 / 1_000_000.0));
        }

        // Drain decoded 48 kHz stereo S16LE audio PCM -> audiod.
        let mut pcm = [0i16; 4096];
        loop {
            let frames = self.audio_ring.read_stereo_i16(&mut pcm);
            if frames == 0 {
                break;
            }
            if let Some(out) = self.audio_out.as_mut() {
                out.push_s16_stereo(&pcm[..frames * 2]);
            }
        }
    }
}

#[derive(MallocSizeOf)]
pub struct SilicaPlayer {
    id: usize,
    #[ignore_malloc_size_of = "Callback"]
    event_cb: GenericCallback<PlayerEvent>,
    #[ignore_malloc_size_of = "Renderer"]
    video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    #[ignore_malloc_size_of = "IPC worker"]
    worker: Arc<Mutex<Option<SessionWorker>>>,
    paused: AtomicBool,
    muted: AtomicBool,
    #[ignore_malloc_size_of = "Primitive atomic"]
    volume_bits: AtomicU64,
    #[ignore_malloc_size_of = "Primitive atomic"]
    rate_bits: AtomicU64,
    #[ignore_malloc_size_of = "Shared stop flag"]
    stopped: Arc<AtomicBool>,
}

impl SilicaPlayer {
    pub fn new(
        id: usize,
        event_cb: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    ) -> Self {
        let worker = Arc::new(Mutex::new(SessionWorker::spawn(true, 1280, 720)));
        let stopped = Arc::new(AtomicBool::new(false));

        // Background pump thread wakes strictly on child `Notification` (zero busy-wait).
        let worker_bg = worker.clone();
        let stopped_bg = stopped.clone();
        let renderer_bg = video_renderer.clone();
        let cb_bg = event_cb.clone();
        let _ = thread::Builder::new()
            .name(format!("silica-media-{id}"))
            .spawn(move || {
                let notify_cap = {
                    let guard = worker_bg.lock().unwrap();
                    guard.as_ref().map(|w| w.notify.slot())
                };
                let Some(ncap) = notify_cap else {
                    return;
                };
                while !stopped_bg.load(Ordering::Acquire) {
                    let _ = wait_notification(ncap, WaitMode::TimeoutNs(250_000_000));
                    if stopped_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let mut guard = worker_bg.lock().unwrap();
                    if let Some(w) = guard.as_mut() {
                        w.drain_outputs(&renderer_bg, &cb_bg);
                    } else {
                        break;
                    }
                }
            });

        let _ = event_cb.send(PlayerEvent::NeedData);

        Self {
            id,
            event_cb,
            video_renderer,
            worker,
            paused: AtomicBool::new(true),
            muted: AtomicBool::new(false),
            volume_bits: AtomicU64::new(1.0f64.to_bits()),
            rate_bits: AtomicU64::new(1.0f64.to_bits()),
            stopped,
        }
    }
}

impl Drop for SilicaPlayer {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let mut guard = self.worker.lock().unwrap();
        if let Some(mut w) = guard.take() {
            let _ = w.client.close();
        }
    }
}

impl MediaInstance for SilicaPlayer {
    fn get_id(&self) -> usize {
        self.id
    }

    fn mute(&self, val: bool) -> Result<(), MediaInstanceError> {
        let _ = self.set_mute(val);
        Ok(())
    }

    fn suspend(&self) -> Result<(), MediaInstanceError> {
        let _ = self.pause();
        Ok(())
    }

    fn resume(&self) -> Result<(), MediaInstanceError> {
        let _ = self.play();
        Ok(())
    }
}

impl Player for SilicaPlayer {
    fn play(&self) -> Result<(), PlayerError> {
        self.paused.store(false, Ordering::Relaxed);
        if let Some(w) = self.worker.lock().unwrap().as_mut() {
            let _ = w.client.set_playing(true);
            w.drain_outputs(&self.video_renderer, &self.event_cb);
        }
        let _ = self.event_cb.send(PlayerEvent::StateChanged(PlaybackState::Playing));
        Ok(())
    }

    fn pause(&self) -> Result<(), PlayerError> {
        self.paused.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker.lock().unwrap().as_mut() {
            let _ = w.client.set_playing(false);
        }
        let _ = self.event_cb.send(PlayerEvent::StateChanged(PlaybackState::Paused));
        Ok(())
    }

    fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    fn can_resume(&self) -> bool {
        true
    }

    fn stop(&self) -> Result<(), PlayerError> {
        self.stopped.store(true, Ordering::Release);
        if let Some(mut w) = self.worker.lock().unwrap().take() {
            let _ = w.client.close();
        }
        let _ = self.event_cb.send(PlayerEvent::StateChanged(PlaybackState::Stopped));
        Ok(())
    }

    fn seek(&self, time: f64) -> Result<(), PlayerError> {
        let target_us = (time.max(0.0) * 1e6) as u64;
        if let Some(w) = self.worker.lock().unwrap().as_mut() {
            let _ = w.client.seek(target_us);
        }
        let _ = self.event_cb.send(PlayerEvent::SeekDone(time));
        Ok(())
    }

    fn set_mute(&self, val: bool) -> Result<(), PlayerError> {
        self.muted.store(val, Ordering::Relaxed);
        let pct = (f64::from_bits(self.volume_bits.load(Ordering::Relaxed)) * 100.0) as u32;
        if let Some(w) = self.worker.lock().unwrap().as_mut() {
            if let Some(out) = w.audio_out.as_mut() {
                out.set_volume(pct, val);
            }
        }
        Ok(())
    }

    fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    fn set_volume(&self, value: f64) -> Result<(), PlayerError> {
        let clamped = value.clamp(0.0, 1.0);
        self.volume_bits.store(clamped.to_bits(), Ordering::Relaxed);
        let pct = (clamped * 100.0) as u32;
        let muted = self.muted.load(Ordering::Relaxed);
        if let Some(w) = self.worker.lock().unwrap().as_mut() {
            if let Some(out) = w.audio_out.as_mut() {
                out.set_volume(pct, muted);
            }
        }
        Ok(())
    }

    fn volume(&self) -> f64 {
        f64::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    fn set_input_size(&self, _size: u64) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_seekable(&self, _seekable: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_download_buffering_enabled(&self, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_playback_rate(&self, rate: f64) -> Result<(), PlayerError> {
        self.rate_bits.store(rate.to_bits(), Ordering::Relaxed);
        Ok(())
    }

    fn playback_rate(&self) -> f64 {
        f64::from_bits(self.rate_bits.load(Ordering::Relaxed))
    }

    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError> {
        let mut guard = self.worker.lock().unwrap();
        let Some(w) = guard.as_mut() else {
            return Err(PlayerError::Backend("media-decoder unavailable".to_owned()));
        };
        let mut offset = 0;
        while offset < data.len() {
            let written = w.bitstream_ring.write(&data[offset..]);
            if written == 0 {
                break;
            }
            offset += written;
            let _ = w.client.push_data(written as u32, false);
            w.drain_outputs(&self.video_renderer, &self.event_cb);
        }
        Ok(())
    }

    fn end_of_stream(&self) -> Result<(), PlayerError> {
        let mut guard = self.worker.lock().unwrap();
        if let Some(w) = guard.as_mut() {
            w.bitstream_ring.set_eos(true);
            let _ = w.client.push_data(0, true);
            w.drain_outputs(&self.video_renderer, &self.event_cb);
        }
        Ok(())
    }

    fn buffered(&self) -> Vec<Range<f64>> {
        vec![]
    }

    fn seekable(&self) -> Vec<Range<f64>> {
        vec![]
    }

    fn set_stream(&self, _stream: &MediaStreamId, _only_stream: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn render_use_gl(&self) -> bool {
        false
    }

    fn set_audio_track(&self, _index: i32, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_video_track(&self, _index: i32, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }
}

/// Decode an untrusted AVIF still image inside an isolated zero-authority
/// `media-decoder` child process (`silica.media.Session`), returning
/// `(width, height, rgba8_pixels)`.
pub fn decode_avif_sandboxed(avif_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if avif_bytes.is_empty() || avif_bytes.len() > 16 * 1024 * 1024 {
        return None;
    }
    let mut w = SessionWorker::spawn(false, 1920, 1080)?;
    let _ = w.client.set_playing(true);

    let mut offset = 0;
    while offset < avif_bytes.len() {
        let n = w.bitstream_ring.write(&avif_bytes[offset..]);
        if n == 0 {
            let _ = wait_notification(w.notify.slot(), WaitMode::TimeoutNs(20_000_000));
            continue;
        }
        offset += n;
        let eos = offset == avif_bytes.len();
        if eos {
            w.bitstream_ring.set_eos(true);
        }
        let _ = w.client.push_data(n as u32, eos);
    }

    let mut bgra = Vec::new();
    for _ in 0..200 {
        let _ = wait_notification(w.notify.slot(), WaitMode::TimeoutNs(25_000_000));
        if let Some(meta) = w.video_pool.read_latest(0, &mut bgra) {
            // Convert BGRA8888 -> RGBA8888 expected by `servo-pixels`.
            let mut rgba = Vec::with_capacity(bgra.len());
            for px in bgra.chunks_exact(4) {
                rgba.push(px[2]);
                rgba.push(px[1]);
                rgba.push(px[0]);
                rgba.push(px[3]);
            }
            let _ = w.client.close();
            return Some((meta.width, meta.height, rgba));
        }
        if let Ok(st) = w.client.poll_status() {
            if st.status.eos {
                break;
            }
        }
    }
    let _ = w.client.close();
    None
}
