/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica `Player` (`HTMLMediaElement`) driving Phase 5's isolated
//! `media-decoder` sandbox (`silica.media.Session`) with `BitstreamRing`,
//! tear-free seqlock `VideoPool` frames, and `audiod` PCM playback.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::{Sender, unbounded};
use log::{debug, warn};
use malloc_size_of_derive::MallocSizeOf;
use servo_base::generic_channel::GenericCallback;
use servo_media_player::audio::AudioRenderer;
use servo_media_player::metadata::Metadata;
use servo_media_player::video::{Buffer, VideoFrame, VideoFrameData, VideoFrameRenderer};
use servo_media_player::{PlaybackState, Player, PlayerError, PlayerEvent, StreamType};
use servo_media_streams::registry::MediaStreamId;
use servo_media_traits::{MediaInstance, MediaInstanceError};

#[cfg(target_os = "silica")]
pub(crate) fn load_media_decoder_elf() -> Option<Vec<u8>> {
    for path in [
        "/ro/media-decoder.elf",
        "/bundle/media-decoder.elf",
        "/bin/media-decoder.elf",
        "/system/bin/media-decoder.elf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    None
}

#[derive(MallocSizeOf)]
struct RawBgraBuffer {
    #[conditional_malloc_size_of]
    data: Arc<Vec<u8>>,
}

impl Buffer for RawBgraBuffer {
    fn to_vec(&self) -> Option<VideoFrameData> {
        Some(VideoFrameData::Raw(self.data.clone()))
    }
}

enum PlayerCmd {
    Play,
    Pause,
    Stop,
    Seek(f64),
    PushData(Vec<u8>),
    EndOfStream,
    SetVolume(f64),
    SetMute(bool),
}

struct PlayerState {
    paused: bool,
    muted: bool,
    volume: f64,
    playback_rate: f64,
    seekable: bool,
    duration_secs: Option<f64>,
    buffered_end: f64,
}

#[derive(MallocSizeOf)]
pub struct SilicaPlayer {
    id: usize,
    #[ignore_malloc_size_of = "channel"]
    cmd_tx: Sender<PlayerCmd>,
    #[ignore_malloc_size_of = "state"]
    state: Arc<Mutex<PlayerState>>,
    #[ignore_malloc_size_of = "flag"]
    alive: Arc<AtomicBool>,
}

impl SilicaPlayer {
    pub fn new(
        id: usize,
        stream_type: StreamType,
        event_cb: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = unbounded::<PlayerCmd>();
        let state = Arc::new(Mutex::new(PlayerState {
            paused: true,
            muted: false,
            volume: 1.0,
            playback_rate: 1.0,
            seekable: stream_type == StreamType::Seekable,
            duration_secs: None,
            buffered_end: 0.0,
        }));
        let alive = Arc::new(AtomicBool::new(true));

        let worker_state = state.clone();
        let worker_alive = alive.clone();
        let _ = std::thread::Builder::new()
            .name(format!("silica-player-{id}"))
            .spawn(move || {
                run_player_worker(
                    id,
                    cmd_rx,
                    worker_state,
                    worker_alive,
                    event_cb,
                    video_renderer,
                    audio_renderer,
                );
            });

        Self {
            id,
            cmd_tx,
            state,
            alive,
        }
    }
}

fn run_player_worker(
    id: usize,
    cmd_rx: crossbeam_channel::Receiver<PlayerCmd>,
    state: Arc<Mutex<PlayerState>>,
    alive: Arc<AtomicBool>,
    event_cb: GenericCallback<PlayerEvent>,
    video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    _audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
) {
    #[cfg(target_os = "silica")]
    {
        use media_ring::{AudioRing, BitstreamRing, PixelFmt, VideoPool};
        use silica_audio::{HEADER_BYTES, OFF_CAPACITY, OFF_READ_POS, OFF_WRITE_POS};
        use silica_native::{
            ChildProc, ChildSpec, NativeChannel, NativeGrant, ObjectType, OwnedMem,
            OwnedObject, WaitMode, grant_slot, raw_recv, rights, signal_notification,
            wait_notification,
        };
        use silica_pkg::app::SLOT_AUDIO;
        use silica_protocols::audio::mixer::{self, SampleFormat};
        use silica_protocols::media::session::{self, Container, PixelFormat};

        let Some(image) = load_media_decoder_elf() else {
            warn!("silica player {id}: media-decoder.elf unavailable");
            let _ = event_cb.send(PlayerEvent::Error("media-decoder unavailable".into()));
            return;
        };

        let Some(ep) = OwnedObject::new(ObjectType::Endpoint, 0) else {
            return;
        };
        let Some(fault_ep) = OwnedObject::new(ObjectType::Endpoint, 0) else {
            return;
        };
        let Some(wake) = OwnedObject::new(ObjectType::Notification, 0) else {
            return;
        };

        let grants = [NativeGrant::lend(ep.slot(), rights::CALL)];
        let spec = ChildSpec {
            image: &image,
            mem_bits: 26, // 64 MiB bounded Untyped sandbox
            aspace_bits: 19,
            space_bits: 10,
            stack_bits: 18,
            id: 0x51A0_0000 | (id as u64),
            exit_ep: 0,
            fault_ep: fault_ep.slot(),
            grants: &grants,
            args: [0; 8],
            options: b"",
        };
        let Some(_child) = ChildProc::spawn(&spec) else {
            let _ = event_cb.send(PlayerEvent::Error("media-decoder spawn failed".into()));
            return;
        };

        // Allocate caller-lent rings: 512 KiB bitstream, 16 MiB video pool (1080p triple-buf), 256 KiB audio.
        let Some(bs_mem) = OwnedMem::new(19) else { return };
        let Some(vp_mem) = OwnedMem::new(24) else { return };
        let Some(ar_mem) = OwnedMem::new(18) else { return };

        let Some(bs_ring) = (unsafe { BitstreamRing::init(bs_mem.as_mut_ptr(), bs_mem.len()) }) else {
            return;
        };
        let Some(video_pool) =
            (unsafe { VideoPool::init(vp_mem.as_mut_ptr(), vp_mem.len(), PixelFmt::Bgra8888) })
        else {
            return;
        };
        let Some(audio_ring) = (unsafe { AudioRing::init(ar_mem.as_mut_ptr(), ar_mem.len()) }) else {
            return;
        };

        let mut client = session::Client::from(NativeChannel::new(ep.slot()));
        let (Some(bs_cap), Some(vp_cap), Some(ar_cap), Some(wake_cap)) = (
            bs_mem.derive_frame(true),
            vp_mem.derive_frame(true),
            ar_mem.derive_frame(true),
            wake.derive(rights::WRITE, 1),
        ) else {
            return;
        };

        if client
            .open(
                Container::Auto,
                PixelFormat::Bgra8888,
                1280,
                720,
                bs_cap,
                vp_cap,
                ar_cap,
                wake_cap,
            )
            .is_err()
        {
            let _ = event_cb.send(PlayerEvent::Error("media session open failed".into()));
            return;
        }

        // Open audiod playback stream for decoded 48 kHz stereo S16LE PCM if audio:play is granted.
        let audio_ep = grant_slot(SLOT_AUDIO as u64);
        let mut audiod_stream = if audio_ep != 0 {
            OwnedMem::new(16).and_then(|ring| {
                let ev = OwnedObject::new(ObjectType::Notification, 0)?;
                let cap_frames = ((ring.len() - HEADER_BYTES) / 4) as u32;
                unsafe {
                    std::ptr::write_bytes(ring.as_mut_ptr(), 0, HEADER_BYTES);
                    (ring.as_mut_ptr().add(OFF_CAPACITY) as *mut u32).write_volatile(cap_frames);
                }
                let mut mc = mixer::Client::from(NativeChannel::new(audio_ep));
                let rep = mc
                    .open_playback_v2(
                        "servo-media",
                        48_000,
                        2,
                        SampleFormat::S16le,
                        ring.derive_frame(true)?,
                        ev.derive(rights::WRITE, 1)?,
                    )
                    .ok()?;
                Some((mc, rep.stream_id, rep.wake, ring, cap_frames, ev))
            })
        } else {
            None
        };

        let _ = event_cb.send(PlayerEvent::NeedData);
        let mut pending_bytes: Vec<u8> = Vec::new();
        let mut pending_off = 0usize;
        let mut input_eos = false;
        let mut metadata_sent = false;
        let mut last_video_seq = 0u64;
        let mut frame_buf = Vec::new();
        let mut pcm_tmp = [0i16; 2048];
        let mut eos_sent = false;

        while alive.load(Ordering::Acquire) {
            // Check for kernel fault notification from the isolated decoder sandbox.
            if raw_recv(fault_ep.slot(), WaitMode::Poll).is_some() {
                warn!("silica player {id}: media-decoder sandbox faulted; isolating cleanly");
                let _ = event_cb.send(PlayerEvent::Error("media-decoder sandbox faulted".into()));
                break;
            }

            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    PlayerCmd::Play => {
                        let _ = client.set_playing(true);
                        let _ = event_cb.send(PlayerEvent::StateChanged(PlaybackState::Playing));
                    },
                    PlayerCmd::Pause => {
                        let _ = client.set_playing(false);
                        let _ = event_cb.send(PlayerEvent::StateChanged(PlaybackState::Paused));
                    },
                    PlayerCmd::Stop => {
                        let _ = client.close();
                        alive.store(false, Ordering::Release);
                        let _ = event_cb.send(PlayerEvent::StateChanged(PlaybackState::Stopped));
                        break;
                    },
                    PlayerCmd::Seek(secs) => {
                        let us = (secs.max(0.0) * 1_000_000.0) as u64;
                        let _ = client.seek(us);
                        let _ = event_cb.send(PlayerEvent::SeekDone(secs));
                    },
                    PlayerCmd::PushData(bytes) => {
                        if pending_off >= pending_bytes.len() {
                            pending_bytes = bytes;
                            pending_off = 0;
                        } else {
                            pending_bytes.extend_from_slice(&bytes);
                        }
                    },
                    PlayerCmd::EndOfStream => {
                        input_eos = true;
                    },
                    PlayerCmd::SetVolume(vol) => {
                        if let Some((ref mut mc, sid, ..)) = audiod_stream {
                            let muted = state.lock().unwrap().muted;
                            let pct = (vol.clamp(0.0, 1.0) * 100.0) as u32;
                            let _ = mc.set_stream_volume(sid, pct, muted);
                        }
                    },
                    PlayerCmd::SetMute(muted) => {
                        if let Some((ref mut mc, sid, ..)) = audiod_stream {
                            let pct = (state.lock().unwrap().volume.clamp(0.0, 1.0) * 100.0) as u32;
                            let _ = mc.set_stream_volume(sid, pct, muted);
                        }
                    },
                }
            }

            // Pump queued compressed bytes into the caller-lent BitstreamRing.
            if pending_off < pending_bytes.len() {
                let wrote = bs_ring.write(&pending_bytes[pending_off..]);
                pending_off += wrote;
                let now_eos = input_eos && pending_off >= pending_bytes.len();
                if now_eos {
                    bs_ring.set_eos(true);
                }
                if wrote > 0 || now_eos {
                    let _ = client.push_data(wrote as u32, now_eos);
                }
                if pending_off >= pending_bytes.len() {
                    pending_bytes.clear();
                    pending_off = 0;
                    if !input_eos {
                        let _ = event_cb.send(PlayerEvent::NeedData);
                    }
                }
            } else if input_eos && !bs_ring.is_eos() {
                bs_ring.set_eos(true);
                let _ = client.push_data(0, true);
            }

            // Wait briefly on decoder wake notification.
            let _ = wait_notification(wake.slot(), WaitMode::TimeoutNs(12_000_000));

            // Read latest tear-free seqlock video frame.
            if let Some(meta) = video_pool.read_latest(last_video_seq, &mut frame_buf) {
                last_video_seq = meta.seq;
                if !metadata_sent {
                    metadata_sent = true;
                    let md = Metadata {
                        duration: None,
                        width: meta.width,
                        height: meta.height,
                        format: "silica-media".into(),
                        is_seekable: state.lock().unwrap().seekable,
                        video_tracks: vec!["video-0".into()],
                        audio_tracks: vec!["audio-0".into()],
                        is_live: false,
                        title: None,
                    };
                    let _ = event_cb.send(PlayerEvent::MetadataUpdated(md));
                }
                if let Some(ref renderer) = video_renderer {
                    let buf: Arc<dyn Buffer> = Arc::new(RawBgraBuffer {
                        data: Arc::new(frame_buf.clone()),
                    });
                    if let Some(vf) = VideoFrame::new(meta.width as i32, meta.height as i32, buf) {
                        renderer.lock().unwrap().render(vf);
                        let _ = event_cb.send(PlayerEvent::VideoFrameUpdated);
                    }
                }
                let pts_secs = meta.pts_us as f64 / 1_000_000.0;
                let _ = event_cb.send(PlayerEvent::PositionChanged(pts_secs));
            }

            // Drain decoded stereo S16LE audio into audiod.
            loop {
                let n = audio_ring.read_stereo_i16(&mut pcm_tmp);
                if n == 0 {
                    break;
                }
                if let Some((_, _, ref wake_cap, ref ring, cap_frames, _)) = audiod_stream {
                    unsafe {
                        let base = ring.as_mut_ptr();
                        let w = (base.add(OFF_WRITE_POS) as *const u32).read_volatile();
                        let r = (base.add(OFF_READ_POS) as *const u32).read_volatile();
                        let free = (cap_frames as usize).saturating_sub(w.wrapping_sub(r) as usize);
                        let to_write = n.min(free);
                        let data = base.add(HEADER_BYTES) as *mut i16;
                        for i in 0..to_write {
                            let slot = ((w as usize).wrapping_add(i)) % (cap_frames as usize);
                            data.add(slot * 2).write_volatile(pcm_tmp[i * 2]);
                            data.add(slot * 2 + 1).write_volatile(pcm_tmp[i * 2 + 1]);
                        }
                        std::sync::atomic::fence(Ordering::Release);
                        (base.add(OFF_WRITE_POS) as *mut u32)
                            .write_volatile(w.wrapping_add(to_write as u32));
                        let _ = signal_notification(wake_cap.slot());
                    }
                }
            }

            if let Ok(st) = client.poll_status() {
                if st.status.info.duration_us > 0 {
                    let dur_s = st.status.info.duration_us as f64 / 1_000_000.0;
                    let mut s = state.lock().unwrap();
                    if s.duration_secs.is_none() {
                        s.duration_secs = Some(dur_s);
                        s.buffered_end = dur_s;
                        let _ = event_cb
                            .send(PlayerEvent::DurationChanged(Some(Duration::from_micros(
                                st.status.info.duration_us,
                            ))));
                    }
                }
                if st.status.eos && !eos_sent {
                    eos_sent = true;
                    debug!("silica player {id}: EOS reached");
                    let _ = event_cb.send(PlayerEvent::EndOfStream);
                }
            }
        }

        if let Some((mut mc, sid, ..)) = audiod_stream {
            let _ = mc.close_stream(sid);
        }
        let _ = client.close();
    }

    #[cfg(not(target_os = "silica"))]
    {
        let _ = (id, cmd_rx, state, alive, event_cb, video_renderer);
    }
}

impl Player for SilicaPlayer {
    fn play(&self) -> Result<(), PlayerError> {
        self.state.lock().unwrap().paused = false;
        let _ = self.cmd_tx.send(PlayerCmd::Play);
        Ok(())
    }

    fn pause(&self) -> Result<(), PlayerError> {
        self.state.lock().unwrap().paused = true;
        let _ = self.cmd_tx.send(PlayerCmd::Pause);
        Ok(())
    }

    fn paused(&self) -> bool {
        self.state.lock().unwrap().paused
    }

    fn can_resume(&self) -> bool {
        true
    }

    fn stop(&self) -> Result<(), PlayerError> {
        self.state.lock().unwrap().paused = true;
        let _ = self.cmd_tx.send(PlayerCmd::Stop);
        Ok(())
    }

    fn seek(&self, time: f64) -> Result<(), PlayerError> {
        if !self.state.lock().unwrap().seekable {
            return Err(PlayerError::NonSeekableStream);
        }
        let _ = self.cmd_tx.send(PlayerCmd::Seek(time));
        Ok(())
    }

    fn seekable(&self) -> Vec<Range<f64>> {
        let s = self.state.lock().unwrap();
        if s.seekable {
            if let Some(d) = s.duration_secs {
                return vec![0.0..d];
            }
        }
        vec![]
    }

    fn set_mute(&self, muted: bool) -> Result<(), PlayerError> {
        self.state.lock().unwrap().muted = muted;
        let _ = self.cmd_tx.send(PlayerCmd::SetMute(muted));
        Ok(())
    }

    fn muted(&self) -> bool {
        self.state.lock().unwrap().muted
    }

    fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
        self.state.lock().unwrap().volume = volume.clamp(0.0, 1.0);
        let _ = self.cmd_tx.send(PlayerCmd::SetVolume(volume));
        Ok(())
    }

    fn volume(&self) -> f64 {
        self.state.lock().unwrap().volume
    }

    fn set_input_size(&self, _size: u64) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_seekable(&self, seekable: bool) -> Result<(), PlayerError> {
        self.state.lock().unwrap().seekable = seekable;
        Ok(())
    }

    fn set_download_buffering_enabled(&self, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_playback_rate(&self, playback_rate: f64) -> Result<(), PlayerError> {
        self.state.lock().unwrap().playback_rate = playback_rate;
        Ok(())
    }

    fn playback_rate(&self) -> f64 {
        self.state.lock().unwrap().playback_rate
    }

    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError> {
        self.cmd_tx
            .send(PlayerCmd::PushData(data))
            .map_err(|_| PlayerError::BufferPushFailed)
    }

    fn end_of_stream(&self) -> Result<(), PlayerError> {
        self.cmd_tx
            .send(PlayerCmd::EndOfStream)
            .map_err(|_| PlayerError::EOSFailed)
    }

    fn buffered(&self) -> Vec<Range<f64>> {
        let end = self.state.lock().unwrap().buffered_end;
        if end > 0.0 {
            vec![0.0..end]
        } else {
            vec![]
        }
    }

    fn set_stream(&self, _stream: &MediaStreamId, _only_stream: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn render_use_gl(&self) -> bool {
        false
    }

    fn set_audio_track(&self, _stream_index: i32, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_video_track(&self, _stream_index: i32, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }
}

impl MediaInstance for SilicaPlayer {
    fn get_id(&self) -> usize {
        self.id
    }

    fn mute(&self, val: bool) -> Result<(), MediaInstanceError> {
        self.set_mute(val).map_err(|_| MediaInstanceError)
    }

    fn suspend(&self) -> Result<(), MediaInstanceError> {
        self.pause().map_err(|_| MediaInstanceError)
    }

    fn resume(&self) -> Result<(), MediaInstanceError> {
        self.play().map_err(|_| MediaInstanceError)
    }
}

impl Drop for SilicaPlayer {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        let _ = self.cmd_tx.send(PlayerCmd::Stop);
    }
}
