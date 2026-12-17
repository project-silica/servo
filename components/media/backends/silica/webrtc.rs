/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica WebRTC controller (`SilicaWebRtcController`) over Silica's
//! UDP ring sockets (`std::net::UdpSocket`) supporting SDP Offer/Answer,
//! ICE host candidates, and real UDP DataChannel framing (text & binary).

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use servo_media_streams::registry::MediaStreamId;
use servo_media_webrtc::thread::InternalEvent;
use servo_media_webrtc::{
    BundlePolicy, DataChannelEvent, DataChannelId, DataChannelInit, DataChannelMessage,
    DataChannelState, GatheringState, IceCandidate, IceConnectionState, SdpType,
    SessionDescription, SignalingState, WebRtcController, WebRtcControllerBackend,
    WebRtcDataChannelResult, WebRtcError, WebRtcResult, WebRtcSignaller,
};

const DC_MAGIC: [u8; 4] = *b"SWDC";
const DC_KIND_TEXT: u8 = 1;
const DC_KIND_BINARY: u8 = 2;

pub struct SilicaWebRtcController {
    signaller: Arc<Mutex<Box<dyn WebRtcSignaller>>>,
    thread: WebRtcController,
    socket: Option<Arc<UdpSocket>>,
    local_addr: Option<SocketAddr>,
    remote_addr: Arc<Mutex<Option<SocketAddr>>>,
    next_dc_id: DataChannelId,
    channels: Arc<Mutex<HashMap<DataChannelId, String>>>,
    alive: Arc<AtomicBool>,
    rx_started: bool,
}

impl SilicaWebRtcController {
    pub fn new(signaller: Box<dyn WebRtcSignaller>, thread: WebRtcController) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").ok().map(Arc::new);
        let local_addr = socket.as_ref().and_then(|s| s.local_addr().ok());
        if let Some(ref sock) = socket {
            let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
        }
        Self {
            signaller: Arc::new(Mutex::new(signaller)),
            thread,
            socket,
            local_addr,
            remote_addr: Arc::new(Mutex::new(None)),
            next_dc_id: 1,
            channels: Arc::new(Mutex::new(HashMap::new())),
            alive: Arc::new(AtomicBool::new(true)),
            rx_started: false,
        }
    }

    fn ensure_rx_thread(&mut self) {
        if self.rx_started {
            return;
        }
        let Some(sock) = self.socket.clone() else {
            return;
        };
        self.rx_started = true;
        let alive = self.alive.clone();
        let signaller = self.signaller.clone();
        let thread = self.thread.clone();
        let remote_addr = self.remote_addr.clone();
        let _ = std::thread::Builder::new()
            .name("silica-webrtc-udp".into())
            .spawn(move || {
                let mut buf = [0u8; 65_536];
                while alive.load(Ordering::Acquire) {
                    let Ok((n, src)) = sock.recv_from(&mut buf) else {
                        continue;
                    };
                    if n < 9 || buf[0..4] != DC_MAGIC {
                        continue;
                    }
                    {
                        let mut ra = remote_addr.lock().unwrap();
                        if ra.is_none() {
                            *ra = Some(src);
                        }
                    }
                    let dc_id = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
                    let kind = buf[8];
                    let payload = &buf[9..n];
                    let msg = if kind == DC_KIND_TEXT {
                        DataChannelMessage::Text(String::from_utf8_lossy(payload).into_owned())
                    } else {
                        DataChannelMessage::Binary(payload.to_vec())
                    };
                    signaller.lock().unwrap().on_data_channel_event(
                        dc_id,
                        DataChannelEvent::OnMessage(msg),
                        &thread,
                    );
                }
            });
    }

    fn build_sdp(&self, ty: SdpType) -> String {
        let port = self.local_addr.map(|a| a.port()).unwrap_or(9);
        let ip = self
            .local_addr
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|| "127.0.0.1".into());
        let setup = match ty {
            SdpType::Offer => "actpass",
            _ => "active",
        };
        format!(
            "v=0\r\n\
             o=- 4611731400430051336 2 IN IP4 {ip}\r\n\
             s=SilicaWebRTC\r\n\
             t=0 0\r\n\
             a=group:BUNDLE 0\r\n\
             m=application {port} UDP/DTLS/SCTP webrtc-datachannel\r\n\
             c=IN IP4 {ip}\r\n\
             a=ice-ufrag:silc\r\n\
             a=ice-pwd:silicaosnativewebrtcpassword0001\r\n\
             a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n\
             a=setup:{setup}\r\n\
             a=mid:0\r\n\
             a=sctp-port:5000\r\n\
             a=candidate:1 1 UDP 2122260223 {ip} {port} typ host\r\n"
        )
    }

    fn parse_candidate_addr(line: &str) -> Option<SocketAddr> {
        let trimmed = line.strip_prefix("a=").unwrap_or(line);
        let rest = trimmed.strip_prefix("candidate:")?;
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() >= 6 {
            let ip = parts[4];
            let port: u16 = parts[5].parse().ok()?;
            format!("{ip}:{port}").parse().ok()
        } else {
            None
        }
    }

    fn extract_remote_from_sdp(&self, sdp: &str) {
        for line in sdp.lines() {
            if let Some(addr) = Self::parse_candidate_addr(line.trim()) {
                *self.remote_addr.lock().unwrap() = Some(addr);
                return;
            }
        }
        // Fallback: parse `c=IN IP4 <ip>` + `m=application <port>`
        let mut ip: Option<&str> = None;
        let mut port: Option<u16> = None;
        for line in sdp.lines() {
            let l = line.trim();
            if let Some(rest) = l.strip_prefix("c=IN IP4 ") {
                ip = Some(rest.trim());
            } else if let Some(rest) = l.strip_prefix("m=application ") {
                port = rest.split_whitespace().next().and_then(|p| p.parse().ok());
            }
        }
        if let (Some(ip), Some(port)) = (ip, port) {
            if port != 0 && port != 9 {
                if let Ok(addr) = format!("{ip}:{port}").parse() {
                    *self.remote_addr.lock().unwrap() = Some(addr);
                }
            }
        }
    }

    fn notify_open_channels(&self) {
        let ids: Vec<DataChannelId> = self.channels.lock().unwrap().keys().copied().collect();
        let sig = self.signaller.lock().unwrap();
        sig.update_ice_connection_state(IceConnectionState::Connected);
        for id in ids {
            sig.on_data_channel_event(
                id,
                DataChannelEvent::StateChange(DataChannelState::Open),
                &self.thread,
            );
            sig.on_data_channel_event(id, DataChannelEvent::Open, &self.thread);
        }
    }
}

impl WebRtcControllerBackend for SilicaWebRtcController {
    fn configure(&mut self, _stun_server: &str, _policy: BundlePolicy) -> WebRtcResult {
        self.ensure_rx_thread();
        Ok(())
    }

    fn set_remote_description(
        &mut self,
        desc: SessionDescription,
        cb: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        self.ensure_rx_thread();
        self.extract_remote_from_sdp(&desc.sdp);
        let new_state = match desc.type_ {
            SdpType::Offer => SignalingState::HaveRemoteOffer,
            SdpType::Answer => SignalingState::Stable,
            SdpType::Pranswer => SignalingState::HaveRemotePranswer,
            SdpType::Rollback => SignalingState::Stable,
        };
        self.signaller.lock().unwrap().update_signaling_state(new_state);
        cb();
        if self.remote_addr.lock().unwrap().is_some() {
            self.notify_open_channels();
        }
        Ok(())
    }

    fn set_local_description(
        &mut self,
        desc: SessionDescription,
        cb: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        self.ensure_rx_thread();
        let new_state = match desc.type_ {
            SdpType::Offer => SignalingState::HaveLocalOffer,
            SdpType::Answer => SignalingState::Stable,
            SdpType::Pranswer => SignalingState::HaveLocalPranswer,
            SdpType::Rollback => SignalingState::Stable,
        };
        {
            let sig = self.signaller.lock().unwrap();
            sig.update_signaling_state(new_state);
            sig.update_gathering_state(GatheringState::Gathering);
            if let Some(addr) = self.local_addr {
                sig.on_ice_candidate(
                    &self.thread,
                    IceCandidate {
                        sdp_mline_index: 0,
                        candidate: format!(
                            "candidate:1 1 UDP 2122260223 {} {} typ host",
                            addr.ip(),
                            addr.port()
                        ),
                    },
                );
            }
            sig.update_gathering_state(GatheringState::Complete);
        }
        cb();
        if self.remote_addr.lock().unwrap().is_some() {
            self.notify_open_channels();
        }
        Ok(())
    }

    fn add_ice_candidate(&mut self, candidate: IceCandidate) -> WebRtcResult {
        if let Some(addr) = Self::parse_candidate_addr(&candidate.candidate) {
            *self.remote_addr.lock().unwrap() = Some(addr);
            self.notify_open_channels();
        }
        Ok(())
    }

    fn create_offer(
        &mut self,
        callback: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        let sdp = self.build_sdp(SdpType::Offer);
        callback(SessionDescription {
            type_: SdpType::Offer,
            sdp,
        });
        Ok(())
    }

    fn create_answer(
        &mut self,
        callback: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        let sdp = self.build_sdp(SdpType::Answer);
        callback(SessionDescription {
            type_: SdpType::Answer,
            sdp,
        });
        Ok(())
    }

    fn add_stream(&mut self, _stream: &MediaStreamId) -> WebRtcResult {
        self.signaller
            .lock()
            .unwrap()
            .on_negotiation_needed(&self.thread);
        Ok(())
    }

    fn create_data_channel(&mut self, init: &DataChannelInit) -> WebRtcDataChannelResult {
        let id = init.id.map(|v| v as usize).unwrap_or_else(|| {
            let cur = self.next_dc_id;
            self.next_dc_id += 1;
            cur
        });
        self.channels.lock().unwrap().insert(id, init.label.clone());
        let sig = self.signaller.lock().unwrap();
        sig.on_data_channel_event(id, DataChannelEvent::NewChannel, &self.thread);
        if self.remote_addr.lock().unwrap().is_some() {
            sig.on_data_channel_event(
                id,
                DataChannelEvent::StateChange(DataChannelState::Open),
                &self.thread,
            );
            sig.on_data_channel_event(id, DataChannelEvent::Open, &self.thread);
        }
        Ok(id)
    }

    fn close_data_channel(&mut self, channel: &DataChannelId) -> WebRtcResult {
        self.channels.lock().unwrap().remove(channel);
        self.signaller
            .lock()
            .unwrap()
            .on_data_channel_event(*channel, DataChannelEvent::Close, &self.thread);
        Ok(())
    }

    fn send_data_channel_message(
        &mut self,
        channel: &DataChannelId,
        message: &DataChannelMessage,
    ) -> WebRtcResult {
        let Some(ref sock) = self.socket else {
            return Err(WebRtcError::Backend("UDP socket unavailable".into()));
        };
        let Some(peer) = *self.remote_addr.lock().unwrap() else {
            return Err(WebRtcError::Backend("remote ICE candidate not set".into()));
        };
        let (kind, payload): (u8, &[u8]) = match message {
            DataChannelMessage::Text(s) => (DC_KIND_TEXT, s.as_bytes()),
            DataChannelMessage::Binary(b) => (DC_KIND_BINARY, b.as_slice()),
        };
        let mut pkt = Vec::with_capacity(9 + payload.len());
        pkt.extend_from_slice(&DC_MAGIC);
        pkt.extend_from_slice(&(*channel as u32).to_le_bytes());
        pkt.push(kind);
        pkt.extend_from_slice(payload);
        sock.send_to(&pkt, peer)
            .map_err(|e| WebRtcError::Backend(e.to_string()))?;
        Ok(())
    }

    fn internal_event(&mut self, _event: InternalEvent) -> WebRtcResult {
        Ok(())
    }

    fn quit(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.signaller.lock().unwrap().close();
    }
}

impl Drop for SilicaWebRtcController {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}
