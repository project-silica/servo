/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Stage 3.2 network process isolation (`bin/servo-net`).
//!
//! Spawns `/bundle/bin/servo-net` via `ChildProc::spawn` out of Servo's own
//! Untyped budget, **moves** (`NativeGrant::give`) OS `net:dns` (`slot 3`) and
//! `net:tcp` (`slot 4`) out of `servoshell` into `servo-net`, and installs
//! `servo-net`'s attenuated proxy endpoints back into slots `3` and `4`.
//!
//! Dropping `NetSandbox` on browser exit destroys `servo-net` and reclaims
//! 100% of its Untyped memory in O(1).

use log::{info, warn};
use silica_native::{
    ChildProc, ChildSpec, NativeGrant, ObjectType, OwnedObject, cap_derive_into, grant_slot,
    inspect_slot, rights,
};

const SERVO_NET_PATH: &str = "/bundle/bin/servo-net";
const SLOT_DNS: u64 = 3;
const SLOT_TCP: u64 = 4;

pub struct NetSandbox {
    _child: ChildProc,
    _proxy_dns: OwnedObject,
    _proxy_tcp: OwnedObject,
    _exit_ep: OwnedObject,
    _fault_ep: OwnedObject,
}

impl NetSandbox {
    /// Start the isolated `servo-net` child process if `/bundle/bin/servo-net`
    /// and at least one OS network grant (`net:dns` or `net:tcp`) are present.
    pub fn start() -> Option<Self> {
        let dns_slot = grant_slot(SLOT_DNS);
        let tcp_slot = grant_slot(SLOT_TCP);
        let has_dns = inspect_slot(dns_slot).is_some_and(|(t, _)| t == ObjectType::Endpoint);
        let has_tcp = inspect_slot(tcp_slot).is_some_and(|(t, _)| t == ObjectType::Endpoint);
        if !has_dns && !has_tcp {
            info!("No network grants present; skipping servo-net sandbox");
            return None;
        }
        let elf = match std::fs::read(SERVO_NET_PATH) {
            Ok(bytes) => bytes,
            Err(e) => {
                warn!("servo-net binary {SERVO_NET_PATH} unreadable ({e}); continuing directly");
                return None;
            },
        };

        let proxy_dns = OwnedObject::new(ObjectType::Endpoint, 0)?;
        let proxy_tcp = OwnedObject::new(ObjectType::Endpoint, 0)?;
        let exit_ep = OwnedObject::new(ObjectType::Endpoint, 0)?;
        let fault_ep = OwnedObject::new(ObjectType::Endpoint, 0)?;

        // Move OS net:dns & net:tcp OUT of servoshell and INTO servo-net (zero ambient caps in servo-net).
        let grants = [
            NativeGrant::lend(proxy_dns.slot(), rights::ALL),
            NativeGrant::lend(proxy_tcp.slot(), rights::ALL),
            if has_dns {
                NativeGrant::give(dns_slot)
            } else {
                NativeGrant::none()
            },
            if has_tcp {
                NativeGrant::give(tcp_slot)
            } else {
                NativeGrant::none()
            },
        ];
        let spec = ChildSpec {
            image: &elf,
            mem_bits: 24,    // 16 MiB bounded Untyped sandbox
            aspace_bits: 18, // 256 KiB page tables
            space_bits: 10,  // 1024 CapSpace slots
            stack_bits: 18,  // 256 KiB stack
            id: 9001,
            exit_ep: exit_ep.slot(),
            fault_ep: fault_ep.slot(),
            grants: &grants,
            args: [0; 8],
            options: b"name=servo-net",
        };
        let child = match ChildProc::spawn(&spec) {
            Some(c) => c,
            None => {
                warn!("ChildProc::spawn(servo-net) failed");
                return None;
            },
        };

        // Install proxy endpoints into the now-vacated slots 3 & 4 so mlibc's
        // `std::net` transparently routes every DNS query & TCP connect through servo-net.
        if has_dns {
            let _ = cap_derive_into(dns_slot, proxy_dns.slot(), rights::CALL, 0);
        }
        if has_tcp {
            let _ = cap_derive_into(tcp_slot, proxy_tcp.slot(), rights::CALL, 0);
        }
        info!("Stage 3.2: isolated servo-net child active (dns={has_dns}, tcp={has_tcp})");

        Some(Self {
            _child: child,
            _proxy_dns: proxy_dns,
            _proxy_tcp: proxy_tcp,
            _exit_ep: exit_ep,
            _fault_ep: fault_ep,
        })
    }
}
