/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica media capture & device monitor:
//! - `audiod` (`silica.audio.Mixer` v2) for audio outputs and microphone capture
//! - `uvc` (`silica.camera.Device`) for camera capture
//! - `silica.session.Picker::request_screencast` (`silica.ui.Screencast`) for screen sharing

use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crossbeam_channel::{Receiver, Sender, unbounded};
use malloc_size_of_derive::MallocSizeOf;
use servo_media_audio::AudioStreamReader;
use servo_media_audio::block::Block;
use servo_media_streams::capture::MediaTrackConstraintSet;
use servo_media_streams::device_monitor::{MediaDeviceInfo, MediaDeviceKind, MediaDeviceMonitor};
use servo_media_streams::registry::{MediaStreamId, register_stream, unregister_stream};
use servo_media_streams::{MediaOutput, MediaSocket, MediaStream, MediaStreamType};

#[cfg(target_os = "silica")]
use silica_audio::{HEADER_BYTES, OFF_CAPACITY, OFF_READ_POS, OFF_WRITE_POS};
#[cfg(target_os = "silica")]
use silica_native::{
    CapHandle, NativeChannel, ObjectType, OwnedMem, OwnedObject, WaitMode, grant_slot, rights,
    wait_notification,
};
#[cfg(target_os = "silica")]
use silica_pkg::app::{SLOT_AUDIO, SLOT_AUDIO_CAPTURE, SLOT_CAMERA};
#[cfg(target_os = "silica")]
use silica_protocols::audio::mixer::{self, SampleFormat};
#[cfg(target_os = "silica")]
use silica_protocols::camera::device as camera_dev;

pub struct SilicaDeviceMonitor;

impl MediaDeviceMonitor for SilicaDeviceMonitor {
    fn enumerate_devices(&self) -> Option<Vec<MediaDeviceInfo>> {
        let mut devices = Vec::new();
        #[cfg(target_os = "silica")]
        {
            let audio_ep = grant_slot(SLOT_AUDIO as u64);
            if audio_ep != 0 {
                let mut client = mixer::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(
                    audio_ep,
                ));
                if let Ok(rep) = client.list_outputs() {
                    for out in rep.outputs.iter() {
                        devices.push(MediaDeviceInfo {
                            device_id: format!("silica-audio-out-{}", out.id),
                            kind: MediaDeviceKind::AudioOutput,
                            label: out.name.to_string(),
                        });
                    }
                }
            }
            let cap_ep = grant_slot(SLOT_AUDIO_CAPTURE as u64);
            if cap_ep != 0 {
                let mut client = mixer::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(
                    cap_ep,
                ));
                if let Ok(rep) = client.list_inputs() {
                    for inp in rep.inputs.iter() {
                        devices.push(MediaDeviceInfo {
                            device_id: format!("silica-audio-in-{}", inp.id),
                            kind: MediaDeviceKind::AudioInput,
                            label: inp.name.to_string(),
                        });
                    }
                }
            }
            let cam_ep = grant_slot(SLOT_CAMERA as u64);
            if cam_ep != 0 {
                let mut client = camera_dev::Client::<NativeChannel, CapHandle>::from(
                    NativeChannel::new(cam_ep),
                );
                if let Ok(info) = client.info() {
                    devices.push(MediaDeviceInfo {
                        device_id: format!("silica-camera-{:04x}:{:04x}", info.vendor_id, info.product_id),
                        kind: MediaDeviceKind::VideoInput,
                        label: info.name.to_string(),
                    });
                }
            }
        }
        Some(devices)
    }
}

#[derive(MallocSizeOf)]
pub struct SilicaMediaSocket {
    #[ignore_malloc_size_of = "channel"]
    _tx: Option<Sender<Vec<u8>>>,
}

impl MediaSocket for SilicaMediaSocket {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub struct SilicaMediaStream {
    id: MediaStreamId,
    ty: MediaStreamType,
    active: Arc<AtomicBool>,
    _rx: Option<Receiver<Vec<u8>>>,
}

impl SilicaMediaStream {
    pub fn new(ty: MediaStreamType) -> Self {
        Self {
            id: MediaStreamId::new(),
            ty,
            active: Arc::new(AtomicBool::new(true)),
            _rx: None,
        }
    }

    pub fn new_with_socket(ty: MediaStreamType) -> (SilicaMediaSocket, Self) {
        let (tx, rx) = unbounded();
        let socket = SilicaMediaSocket { _tx: Some(tx) };
        let stream = Self {
            id: MediaStreamId::new(),
            ty,
            active: Arc::new(AtomicBool::new(true)),
            _rx: Some(rx),
        };
        (socket, stream)
    }
}

impl MediaStream for SilicaMediaStream {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_mut_any(&mut self) -> &mut dyn Any {
        self
    }

    fn set_id(&mut self, id: MediaStreamId) {
        self.id = id;
    }

    fn ty(&self) -> MediaStreamType {
        self.ty
    }
}

impl Drop for SilicaMediaStream {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        unregister_stream(&self.id);
    }
}

pub struct SilicaMediaOutput;

impl SilicaMediaOutput {
    pub fn new() -> Self {
        Self
    }
}

impl MediaOutput for SilicaMediaOutput {
    fn add_stream(&mut self, _stream: &MediaStreamId) {}
}

pub fn create_audio_capture_stream(_constraints: MediaTrackConstraintSet) -> Option<MediaStreamId> {
    #[cfg(target_os = "silica")]
    {
        let cap_ep = grant_slot(SLOT_AUDIO_CAPTURE as u64);
        if cap_ep == 0 {
            return None;
        }
        let ring = OwnedMem::new(15)?; // 32 KiB caller-lent capture ring
        let events = OwnedObject::new(ObjectType::Notification, 0)?;
        let cap_frames = ((ring.len() - HEADER_BYTES) / 8) as u32;
        unsafe {
            std::ptr::write_bytes(ring.as_mut_ptr(), 0, HEADER_BYTES);
            (ring.as_mut_ptr().add(OFF_CAPACITY) as *mut u32).write_volatile(cap_frames);
        }
        let mut client = mixer::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(cap_ep));
        let rep = client
            .open_capture(
                "servo-mic",
                48_000,
                2,
                SampleFormat::F32le,
                ring.derive_frame(true)?,
                events.derive(rights::WRITE, 1)?,
            )
            .ok()?;

        let stream = SilicaMediaStream::new(MediaStreamType::Audio);
        let active = stream.active.clone();
        let stream_id = rep.stream_id;
        let _ = std::thread::Builder::new()
            .name("silica-mic-capture".into())
            .spawn(move || {
                while active.load(Ordering::Acquire) {
                    if wait_notification(events.slot(), WaitMode::TimeoutNs(50_000_000)).is_none() {
                        continue;
                    }
                    unsafe {
                        let base = ring.as_mut_ptr();
                        let w = (base.add(OFF_WRITE_POS) as *const u32).read_volatile();
                        (base.add(OFF_READ_POS) as *mut u32).write_volatile(w);
                    }
                }
                let _ = client.close_stream(stream_id);
            });

        return Some(register_stream(Arc::new(Mutex::new(stream))));
    }
    #[cfg(not(target_os = "silica"))]
    {
        None
    }
}

pub fn create_video_capture_stream(_constraints: MediaTrackConstraintSet) -> Option<MediaStreamId> {
    #[cfg(target_os = "silica")]
    {
        let cam_ep = grant_slot(SLOT_CAMERA as u64);
        if cam_ep == 0 {
            return None;
        }
        let mut client =
            camera_dev::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(cam_ep));
        let modes = client.modes().ok()?;
        if modes.modes.is_empty() {
            return None;
        }
        let ring = OwnedMem::new(22)?; // 4 MiB caller-lent camera frame ring
        let ready = OwnedObject::new(ObjectType::Notification, 0)?;
        let _opened = client
            .open_stream(0, ring.derive_frame(true)?, ready.derive(rights::WRITE, 1)?)
            .ok()?;
        client.start().ok()?;

        let stream = SilicaMediaStream::new(MediaStreamType::Video);
        let active = stream.active.clone();
        let _ = std::thread::Builder::new()
            .name("silica-cam-capture".into())
            .spawn(move || {
                while active.load(Ordering::Acquire) {
                    let _ = wait_notification(ready.slot(), WaitMode::TimeoutNs(50_000_000));
                    match client.next_frame() {
                        Ok(_) => {},
                        Err(_) => break, // revoked or closed
                    }
                }
                let _ = client.stop();
                let _ = client.close_stream();
            });
        return Some(register_stream(Arc::new(Mutex::new(stream))));
    }
    #[cfg(not(target_os = "silica"))]
    {
        None
    }
}

pub struct SilicaStreamReader {
    _id: MediaStreamId,
    _sample_rate: f32,
}

impl SilicaStreamReader {
    pub fn new(id: MediaStreamId, sample_rate: f32) -> Self {
        Self {
            _id: id,
            _sample_rate: sample_rate,
        }
    }
}

impl AudioStreamReader for SilicaStreamReader {
    fn pull(&self) -> Block {
        Block::default()
    }

    fn start(&self) {}
    fn stop(&self) {}
}
