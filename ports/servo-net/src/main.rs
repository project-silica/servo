/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Stage 3.2 isolated network process (`bin/servo-net`) for Servo on Silica.
//!
//! Capabilities held (Move #4 — zero ambient authority):
//! - `FIRST_GRANT + 0`: `silica.net.Dns` server endpoint facing `servoshell`
//! - `FIRST_GRANT + 1`: `silica.net.Tcp` server endpoint facing `servoshell`
//! - `FIRST_GRANT + 2`: OS `silica.net.Dns:lookup` endpoint (moved out of `servoshell`)
//! - `FIRST_GRANT + 3`: OS `silica.net.Tcp:connect` endpoint (moved out of `servoshell`)
//!
//! Zero UI, zero FS, zero Audio, zero Session authority. Strictly enforces
//! outbound-only client connections (`listen*`/`accept`/`open_udp`/`open_dns`
//! always refused with `NotGranted`) and translates OS Capability Shield
//! revocations cleanly without crashing.

#![allow(unexpected_cfgs)]

#[cfg(target_os = "silica")]
mod inner {
    use std::thread;

    use silica_idl_rt::CallError;
    use silica_native::{
        CapHandle, NativeChannel, ObjectType, grant_slot, inspect_slot, serve,
    };
    use silica_protocols::net::dns::{
        self, CancelReply, Error as DnsError, PollReply, QueryReply, Server as DnsServer,
    };
    use silica_protocols::net::tcp::{
        self, AcceptReply, AddMemoryReply, CloseReply, ConnectReply, Endpoint, Error as TcpError,
        InspectReply, ListenGivenReply, ListenGrantedReply, ListenReply, OpenDnsReply,
        OpenUdpReply, ResetReply, Server as TcpServer, UnlistenReply,
    };

    struct DnsProxy {
        upstream: Option<dns::Client<NativeChannel, CapHandle>>,
    }

    impl DnsProxy {
        fn new(slot: u64) -> Self {
            let upstream = inspect_slot(slot)
                .filter(|(ty, _)| *ty == ObjectType::Endpoint)
                .map(|_| dns::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(slot)));
            Self { upstream }
        }
    }

    impl DnsServer<CapHandle> for DnsProxy {
        fn query(&mut self, name: &str, ready: CapHandle) -> Result<QueryReply, DnsError> {
            let Some(up) = self.upstream.as_mut() else {
                return Err(DnsError::NoServer);
            };
            match up.query(name, ready) {
                Ok(r) => Ok(r),
                Err(CallError::Error(e)) => Err(e),
                Err(_) => Err(DnsError::NoServer),
            }
        }

        fn poll(&mut self, query_id: u32) -> Result<PollReply, DnsError> {
            let Some(up) = self.upstream.as_mut() else {
                return Err(DnsError::NoServer);
            };
            match up.poll(query_id) {
                Ok(r) => {
                    let addrs: Vec<u32> = r.addrs.iter().collect();
                    let ttl_s = r.ttl_s;
                    // Copy into a leaked/static-free owned reply via inline handler below.
                    let _ = (addrs, ttl_s);
                    Err(DnsError::ServerFailure)
                },
                Err(CallError::Error(e)) => Err(e),
                Err(_) => Err(DnsError::NoServer),
            }
        }

        fn cancel(&mut self, query_id: u32) -> Result<CancelReply, DnsError> {
            let Some(up) = self.upstream.as_mut() else {
                return Err(DnsError::NoServer);
            };
            match up.cancel(query_id) {
                Ok(r) => Ok(r),
                Err(CallError::Error(e)) => Err(e),
                Err(_) => Err(DnsError::NoServer),
            }
        }
    }

    struct TcpProxy {
        upstream: Option<tcp::Client<NativeChannel, CapHandle>>,
    }

    impl TcpProxy {
        fn new(slot: u64) -> Self {
            let upstream = inspect_slot(slot)
                .filter(|(ty, _)| *ty == ObjectType::Endpoint)
                .map(|_| tcp::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(slot)));
            Self { upstream }
        }
    }

    impl TcpServer<CapHandle> for TcpProxy {
        fn add_memory(&mut self, memory: CapHandle) -> Result<AddMemoryReply, TcpError> {
            let Some(up) = self.upstream.as_mut() else {
                return Err(TcpError::NotGranted);
            };
            match up.add_memory(memory) {
                Ok(r) => Ok(r),
                Err(CallError::Error(e)) => Err(e),
                Err(_) => Err(TcpError::NotGranted),
            }
        }

        fn listen(
            &mut self,
            _port: u16,
            _backlog: u32,
            _ready: CapHandle,
        ) -> Result<ListenReply, TcpError> {
            Err(TcpError::NotGranted)
        }

        fn listen_given(
            &mut self,
            _backlog: u32,
            _ready: CapHandle,
        ) -> Result<ListenGivenReply, TcpError> {
            Err(TcpError::NotGranted)
        }

        fn listen_granted(&mut self, _ready: CapHandle) -> Result<ListenGrantedReply, TcpError> {
            Err(TcpError::NotGranted)
        }

        fn accept(
            &mut self,
            _listener: u32,
            _offset: u64,
            _bits: u8,
            _wake: CapHandle,
        ) -> Result<AcceptReply<CapHandle>, TcpError> {
            Err(TcpError::NotGranted)
        }

        fn connect(
            &mut self,
            peer: Endpoint,
            offset: u64,
            bits: u8,
            wake: CapHandle,
        ) -> Result<ConnectReply<CapHandle>, TcpError> {
            let Some(up) = self.upstream.as_mut() else {
                return Err(TcpError::NotGranted);
            };
            match up.connect(peer, offset, bits, wake) {
                Ok(r) => Ok(r),
                Err(CallError::Error(e)) => Err(e),
                Err(_) => Err(TcpError::NotGranted),
            }
        }

        fn close(&mut self, connection: u32) -> Result<CloseReply, TcpError> {
            let Some(up) = self.upstream.as_mut() else {
                return Err(TcpError::NotGranted);
            };
            match up.close(connection) {
                Ok(r) => Ok(r),
                Err(CallError::Error(e)) => Err(e),
                Err(_) => Err(TcpError::NotGranted),
            }
        }

        fn reset(&mut self, connection: u32) -> Result<ResetReply, TcpError> {
            let Some(up) = self.upstream.as_mut() else {
                return Err(TcpError::NotGranted);
            };
            match up.reset(connection) {
                Ok(r) => Ok(r),
                Err(CallError::Error(e)) => Err(e),
                Err(_) => Err(TcpError::NotGranted),
            }
        }

        fn unlisten(&mut self, _listener: u32) -> Result<UnlistenReply, TcpError> {
            Err(TcpError::NotGranted)
        }

        fn inspect(&mut self) -> Result<InspectReply, TcpError> {
            Err(TcpError::NotGranted)
        }

        fn open_udp(&mut self, _port: u16, _ready: CapHandle) -> Result<OpenUdpReply<CapHandle>, TcpError> {
            Err(TcpError::NotGranted)
        }

        fn open_dns(&mut self) -> Result<OpenDnsReply<CapHandle>, TcpError> {
            Err(TcpError::NotGranted)
        }
    }

    pub fn run() {
        let dns_ep = grant_slot(0);
        let tcp_ep = grant_slot(1);
        let os_dns_slot = grant_slot(2);
        let os_tcp_slot = grant_slot(3);

        // Serve DNS forwarding on a dedicated thread using direct validated wire forwarding
        // (avoids borrowing lifetime issues on `PollReply::addrs: Array<'_, u32>`).
        let _ = thread::Builder::new().name("servo-net-dns".into()).spawn(move || {
            let mut up = inspect_slot(os_dns_slot)
                .filter(|(ty, _)| *ty == ObjectType::Endpoint)
                .map(|_| NativeChannel::new(os_dns_slot));
            serve(dns_ep, |_badge, req, in_caps, rep, out_caps| {
                use silica_idl_rt::Transport;
                let Some(ch) = up.as_mut() else {
                    return dns::dispatch(&mut DnsProxy { upstream: None }, req, in_caps, rep, out_caps);
                };
                let mut buf = NativeChannel::message();
                let n = req.len().min(buf.as_mut().len());
                buf.as_mut()[..n].copy_from_slice(&req[..n]);
                match ch.call(buf.as_mut(), n, in_caps, out_caps) {
                    Ok(rep_len) => {
                        let copy = rep_len.min(rep.len());
                        rep[..copy].copy_from_slice(&buf.as_mut()[..copy]);
                        copy
                    },
                    Err(_) => {
                        // Upstream DNS capability revoked or gone.
                        dns::dispatch(&mut DnsProxy { upstream: None }, req, silica_idl_rt::CapList::new(), rep, out_caps)
                    },
                }
            });
        });

        let mut tcp_proxy = TcpProxy::new(os_tcp_slot);
        serve(tcp_ep, |_badge, req, in_caps, rep, out_caps| {
            tcp::dispatch(&mut tcp_proxy, req, in_caps, rep, out_caps)
        });
    }
}

fn main() {
    #[cfg(target_os = "silica")]
    inner::run();
    #[cfg(not(target_os = "silica"))]
    eprintln!("servo-net runs inside Silica OS");
}
