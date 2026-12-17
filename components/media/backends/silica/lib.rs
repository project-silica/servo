/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica OS media backend for Servo (`servo-media-silica`).
//!
//! Connects Servo's media traits directly to Silica's capability-scoped OS services:
//! - Audio playback & capture -> `audiod` (`silica.audio.Mixer` v2, zero idle wakeups)
//! - Audio/video demux & decode -> isolated `media-decoder` sandbox (`silica.media.Session`)
//! - Camera & screen capture -> `uvc` (`silica.camera.Device`) & `silica.ui.Screencast`
//! - WebRTC -> native UDP ICE + SDP + DataChannel/media transport

mod audio_sink;
mod capture;
#[cfg(target_os = "silica")]
mod decoder;
mod player;
mod webrtc;

use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use mime::Mime;
use servo_base::generic_channel::GenericCallback;
use servo_media::{Backend, BackendInit, SupportsMediaType};
use servo_media_audio::context::{AudioContext, AudioContextOptions};
use servo_media_audio::decoder::AudioDecoder;
use servo_media_audio::sink::AudioSinkError;
use servo_media_audio::{AudioBackend, AudioStreamReader};
use servo_media_player::context::PlayerGLContext;
use servo_media_player::{Player, PlayerEvent, StreamType, audio, video};
use servo_media_streams::capture::MediaTrackConstraintSet;
use servo_media_streams::device_monitor::MediaDeviceMonitor;
use servo_media_streams::registry::{MediaStreamId, register_stream};
use servo_media_streams::{MediaOutput, MediaSocket, MediaStreamType};
use servo_media_traits::ClientContextId;
use servo_media_webrtc::{WebRtcBackend, WebRtcController, WebRtcSignaller};

pub use audio_sink::{SilicaAudioDecoder, SilicaAudioSink};
pub use capture::{
    SilicaDeviceMonitor, SilicaMediaOutput, SilicaMediaSocket, SilicaMediaStream,
    SilicaStreamReader,
};
pub use player::SilicaPlayer;
pub use webrtc::SilicaWebRtcController;

static NEXT_INSTANCE_ID: AtomicUsize = AtomicUsize::new(1);

pub struct SilicaBackend;

impl BackendInit for SilicaBackend {
    fn init() -> Box<dyn Backend> {
        Box::new(SilicaBackend)
    }
}

impl Backend for SilicaBackend {
    fn create_audiostream(&self) -> MediaStreamId {
        register_stream(Arc::new(Mutex::new(SilicaMediaStream::new(
            MediaStreamType::Audio,
        ))))
    }

    fn create_videostream(&self) -> MediaStreamId {
        register_stream(Arc::new(Mutex::new(SilicaMediaStream::new(
            MediaStreamType::Video,
        ))))
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        Box::new(SilicaMediaOutput::new())
    }

    fn create_audioinput_stream(&self, constraints: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        capture::create_audio_capture_stream(constraints)
    }

    fn create_stream_and_socket(
        &self,
        ty: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        let (socket, stream) = SilicaMediaStream::new_with_socket(ty);
        let id = register_stream(Arc::new(Mutex::new(stream)));
        (Box::new(socket), id)
    }

    fn create_videoinput_stream(&self, constraints: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        capture::create_video_capture_stream(constraints)
    }

    fn create_player(
        &self,
        _id: &ClientContextId,
        stream_type: StreamType,
        sender: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn video::VideoFrameRenderer>>>,
        audio_renderer: Option<Arc<Mutex<dyn audio::AudioRenderer>>>,
        _gl_context: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>> {
        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        Arc::new(Mutex::new(SilicaPlayer::new(
            instance_id,
            stream_type,
            sender,
            video_renderer,
            audio_renderer,
        )))
    }

    fn create_audio_context(
        &self,
        id: &ClientContextId,
        options: AudioContextOptions,
    ) -> Result<Arc<Mutex<AudioContext>>, AudioSinkError> {
        let (sender, _) = std::sync::mpsc::channel();
        let sender = Arc::new(Mutex::new(sender));
        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(Mutex::new(AudioContext::new::<Self>(
            instance_id,
            id,
            sender,
            options,
        )?)))
    }

    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController {
        WebRtcController::new::<Self>(signaller)
    }

    fn can_play_type(&self, media_type: &str) -> SupportsMediaType {
        let Ok(mime) = Mime::from_str(media_type.trim()) else {
            return SupportsMediaType::No;
        };
        let essence = mime.essence_str();
        let container_ok = matches!(
            essence,
            "video/mp4"
                | "audio/mp4"
                | "video/webm"
                | "audio/webm"
                | "audio/ogg"
                | "video/ogg"
                | "application/ogg"
                | "audio/mpeg"
                | "audio/mp3"
                | "audio/wav"
                | "audio/x-wav"
                | "audio/wave"
                | "audio/flac"
                | "audio/aac"
                | "audio/opus"
                | "video/x-matroska"
                | "audio/x-matroska"
        );
        if !container_ok {
            return SupportsMediaType::No;
        }
        let Some(codecs_param) = mime.get_param("codecs") else {
            return SupportsMediaType::Maybe;
        };
        let mut any_codec = false;
        for raw_codec in codecs_param.as_str().split(',') {
            let codec = raw_codec.trim().trim_matches('"').to_ascii_lowercase();
            if codec.is_empty() {
                continue;
            }
            any_codec = true;
            let supported = codec.starts_with("av01")
                || codec.starts_with("vp9")
                || codec.starts_with("vp09")
                || codec.starts_with("vp8")
                || codec.starts_with("vp08")
                || codec.starts_with("avc1")
                || codec.starts_with("avc3")
                || codec == "opus"
                || codec == "vorbis"
                || codec == "flac"
                || codec == "mp3"
                || codec.starts_with("mp4a")
                || codec == "pcm";
            if !supported {
                return SupportsMediaType::No;
            }
        }
        if any_codec {
            SupportsMediaType::Probably
        } else {
            SupportsMediaType::Maybe
        }
    }

    fn get_device_monitor(&self) -> Box<dyn MediaDeviceMonitor> {
        Box::new(SilicaDeviceMonitor)
    }
}

impl AudioBackend for SilicaBackend {
    type Sink = SilicaAudioSink;

    fn make_decoder() -> Box<dyn AudioDecoder> {
        Box::new(SilicaAudioDecoder)
    }

    fn make_sink() -> Result<Self::Sink, AudioSinkError> {
        Ok(SilicaAudioSink::new())
    }

    fn make_streamreader(
        id: MediaStreamId,
        sample_rate: f32,
    ) -> Result<Box<dyn AudioStreamReader + Send>, AudioSinkError> {
        Ok(Box::new(SilicaStreamReader::new(id, sample_rate)))
    }
}

impl WebRtcBackend for SilicaBackend {
    type Controller = SilicaWebRtcController;

    fn construct_webrtc_controller(
        signaller: Box<dyn WebRtcSignaller>,
        thread: WebRtcController,
    ) -> Self::Controller {
        SilicaWebRtcController::new(signaller, thread)
    }
}
