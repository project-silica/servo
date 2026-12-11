/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Silica capability-native `servo-media` backend backed by `project-silica/media`
//! (`media-decoder` sandbox) and `audiod` (`silica.audio.Mixer`).

mod audio_sink;
pub mod player;

use std::any::Any;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use malloc_size_of_derive::MallocSizeOf;
use servo_base::generic_channel::GenericCallback;
use servo_media::{Backend, BackendInit, SupportsMediaType};
use servo_media_audio::block::Block;
use servo_media_audio::context::{AudioContext, AudioContextOptions};
use servo_media_audio::decoder::{AudioDecoder, AudioDecoderCallbacks, AudioDecoderOptions};
use servo_media_audio::sink::AudioSinkError;
use servo_media_audio::{AudioBackend, AudioStreamReader};
use servo_media_player::context::PlayerGLContext;
use servo_media_player::{Player, PlayerEvent, StreamType, audio, video};
use servo_media_streams::capture::MediaTrackConstraintSet;
use servo_media_streams::device_monitor::{MediaDeviceInfo, MediaDeviceMonitor};
use servo_media_streams::registry::{MediaStreamId, register_stream, unregister_stream};
use servo_media_streams::{MediaOutput, MediaSocket, MediaStream, MediaStreamType};
use servo_media_traits::ClientContextId;
use servo_media_webrtc::{
    BundlePolicy, DataChannelId, DataChannelInit, DataChannelMessage, IceCandidate,
    SessionDescription, WebRtcBackend, WebRtcController, WebRtcControllerBackend,
    WebRtcDataChannelResult, WebRtcResult, WebRtcSignaller, thread,
};

pub use crate::audio_sink::SilicaAudioSink;
pub use crate::player::{SilicaPlayer, decode_avif_sandboxed};

pub struct SilicaBackend {
    next_id: AtomicUsize,
}

impl BackendInit for SilicaBackend {
    fn init() -> Box<dyn Backend> {
        Box::new(SilicaBackend {
            next_id: AtomicUsize::new(1),
        })
    }
}

impl Backend for SilicaBackend {
    fn create_audiostream(&self) -> MediaStreamId {
        register_stream(Arc::new(Mutex::new(SilicaMediaStream {
            id: MediaStreamId::new(),
            ty: MediaStreamType::Audio,
        })))
    }

    fn create_videostream(&self) -> MediaStreamId {
        register_stream(Arc::new(Mutex::new(SilicaMediaStream {
            id: MediaStreamId::new(),
            ty: MediaStreamType::Video,
        })))
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        Box::new(SilicaMediaOutput)
    }

    fn create_audioinput_stream(&self, _: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        None
    }

    fn create_stream_and_socket(
        &self,
        ty: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        let id = register_stream(Arc::new(Mutex::new(SilicaMediaStream {
            id: MediaStreamId::new(),
            ty,
        })));
        (Box::new(SilicaSocket), id)
    }

    fn create_videoinput_stream(&self, _: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        None
    }

    fn create_player(
        &self,
        _id: &ClientContextId,
        _stream_type: StreamType,
        sender: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn video::VideoFrameRenderer>>>,
        _audio_renderer: Option<Arc<Mutex<dyn audio::AudioRenderer>>>,
        _gl_context: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        Arc::new(Mutex::new(SilicaPlayer::new(id, sender, video_renderer)))
    }

    fn create_audio_context(
        &self,
        id: &ClientContextId,
        options: AudioContextOptions,
    ) -> Result<Arc<Mutex<AudioContext>>, AudioSinkError> {
        let (sender, _) = mpsc::channel();
        let sender = Arc::new(Mutex::new(sender));
        let ctx_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(Mutex::new(AudioContext::new::<Self>(
            ctx_id, id, sender, options,
        )?)))
    }

    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController {
        WebRtcController::new::<Self>(signaller)
    }

    fn can_play_type(&self, media_type: &str) -> SupportsMediaType {
        let lower = media_type.trim().to_ascii_lowercase();
        let (mime, rest) = lower
            .split_once(';')
            .map(|(m, r)| (m.trim(), Some(r)))
            .unwrap_or((lower.as_str(), None));
        let supported_container = matches!(
            mime,
            "video/webm" |
                "video/mp4" |
                "video/x-matroska" |
                "audio/webm" |
                "audio/ogg" |
                "audio/mp4" |
                "audio/mpeg" |
                "audio/flac" |
                "audio/wav" |
                "audio/x-wav" |
                "audio/aac"
        );
        if !supported_container {
            return SupportsMediaType::No;
        }
        if let Some(params) = rest {
            if let Some(idx) = params.find("codecs=") {
                let codecs = params[idx + 7..].trim_matches(|c| c == '"' || c == '\'' || c == ' ');
                let all_ok = codecs.split(',').all(|c| {
                    let c = c.trim();
                    c.starts_with("av01") ||
                        c.starts_with("vp09") ||
                        c.starts_with("vp9") ||
                        c.starts_with("vp8") ||
                        c.starts_with("avc1") ||
                        c.starts_with("avc3") ||
                        c.starts_with("mp4a") ||
                        c == "opus" ||
                        c == "vorbis" ||
                        c == "flac" ||
                        c == "mp3"
                });
                return if all_ok {
                    SupportsMediaType::Probably
                } else {
                    SupportsMediaType::No
                };
            }
        }
        SupportsMediaType::Maybe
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
        _id: MediaStreamId,
        _sample_rate: f32,
    ) -> Result<Box<dyn AudioStreamReader + Send>, AudioSinkError> {
        Ok(Box::new(SilicaStreamReader))
    }
}

impl WebRtcBackend for SilicaBackend {
    type Controller = SilicaWebRtcController;

    fn construct_webrtc_controller(
        _: Box<dyn WebRtcSignaller>,
        _: WebRtcController,
    ) -> Self::Controller {
        SilicaWebRtcController
    }
}

struct SilicaAudioDecoder;
impl AudioDecoder for SilicaAudioDecoder {
    fn decode(&self, _: Vec<u8>, _: AudioDecoderCallbacks, _: Option<AudioDecoderOptions>) {}
}

struct SilicaStreamReader;
impl AudioStreamReader for SilicaStreamReader {
    fn pull(&self) -> Block {
        Default::default()
    }
    fn start(&self) {}
    fn stop(&self) {}
}

#[derive(MallocSizeOf)]
struct SilicaSocket;
impl MediaSocket for SilicaSocket {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct SilicaMediaStream {
    id: MediaStreamId,
    ty: MediaStreamType,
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
        unregister_stream(&self.id);
    }
}

struct SilicaMediaOutput;
impl MediaOutput for SilicaMediaOutput {
    fn add_stream(&mut self, _: &MediaStreamId) {}
}

pub struct SilicaWebRtcController;
impl WebRtcControllerBackend for SilicaWebRtcController {
    fn configure(&mut self, _: &str, _: BundlePolicy) -> WebRtcResult {
        Ok(())
    }
    fn set_remote_description(
        &mut self,
        _: SessionDescription,
        _: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        Ok(())
    }
    fn set_local_description(
        &mut self,
        _: SessionDescription,
        _: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        Ok(())
    }
    fn add_ice_candidate(&mut self, _: IceCandidate) -> WebRtcResult {
        Ok(())
    }
    fn create_offer(&mut self, _: Box<dyn FnOnce(SessionDescription) + Send + 'static>) -> WebRtcResult {
        Ok(())
    }
    fn create_answer(
        &mut self,
        _: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        Ok(())
    }
    fn add_stream(&mut self, _: &MediaStreamId) -> WebRtcResult {
        Ok(())
    }
    fn create_data_channel(&mut self, _: &DataChannelInit) -> WebRtcDataChannelResult {
        Ok(0)
    }
    fn close_data_channel(&mut self, _: &DataChannelId) -> WebRtcResult {
        Ok(())
    }
    fn send_data_channel_message(
        &mut self,
        _: &DataChannelId,
        _: &DataChannelMessage,
    ) -> WebRtcResult {
        Ok(())
    }
    fn internal_event(&mut self, _: thread::InternalEvent) -> WebRtcResult {
        Ok(())
    }
    fn quit(&mut self) {}
}

struct SilicaDeviceMonitor;
impl MediaDeviceMonitor for SilicaDeviceMonitor {
    fn enumerate_devices(&self) -> Option<Vec<MediaDeviceInfo>> {
        Some(vec![])
    }
}
