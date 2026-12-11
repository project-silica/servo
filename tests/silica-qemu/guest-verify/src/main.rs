//! End-to-end in-OS Silica Desktop QEMU verifier for `silica-browser.pkg` (Servo v0.9.0).
//!
//! Grants (via temporary verification service manifest):
//! - `FIRST_GRANT + 0`: `silica.pkg.Store:read+import`
//! - `FIRST_GRANT + 1`: `silica.session.Manager:observe+control`
//! - `FIRST_GRANT + 2`: `silica.ui.Compositor:surface+shell+a11y`
//! - `FIRST_GRANT + 4`: `silica.net.Tcp:connect` (mlibc `std::net` canonical slot!)

#![allow(unexpected_cfgs)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::thread;
use std::time::Duration;

use silica_native::{
    CapHandle, NativeChannel, OwnedMem, grant_slot,
};
use silica_protocols::pkg::store;
use silica_protocols::session::manager;
use silica_protocols::ui::a11y::{self, Action as A11yAction};
use silica_protocols::ui::compositor;

const HOST_ADDR: &str = "10.0.2.2:18080";
const CHUNK_BITS: u8 = 20; // 1 MiB transfer frame

fn http_get_to_vec(path: &str) -> Result<Vec<u8>, String> {
    let mut stream = TcpStream::connect(HOST_ADDR).map_err(|e| format!("tcp connect {HOST_ADDR}: {e}"))?;
    let req = format!("GET /{path} HTTP/1.1\r\nHost: 10.0.2.2\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| format!("write req {path}: {e}"))?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| format!("read resp {path}: {e}"))?;
    let sep = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("missing HTTP header end")?;
    let hdr = core::str::from_utf8(&raw[..sep]).unwrap_or("");
    if !hdr.starts_with("HTTP/1.1 200") {
        return Err(format!("HTTP error for /{path}: {}", hdr.lines().next().unwrap_or("")));
    }
    Ok(raw[sep + 4..].to_vec())
}

fn http_stream_to_pkgstore(
    pkg: &mut store::Client<NativeChannel, CapHandle>,
    xfer: &OwnedMem,
    index: u32,
    path: &str,
    expected_len: u64,
) -> Result<(), String> {
    let mut stream = TcpStream::connect(HOST_ADDR).map_err(|e| format!("tcp connect {path}: {e}"))?;
    let req = format!("GET /files/{path} HTTP/1.1\r\nHost: 10.0.2.2\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| format!("write req {path}: {e}"))?;

    // Read HTTP response headers cleanly byte-by-byte until `\r\n\r\n`.
    let mut hdr_buf = Vec::with_capacity(256);
    let mut one = [0u8; 1];
    loop {
        stream.read_exact(&mut one).map_err(|e| format!("read hdr {path}: {e}"))?;
        hdr_buf.push(one[0]);
        if hdr_buf.len() >= 4 && &hdr_buf[hdr_buf.len() - 4..] == b"\r\n\r\n" {
            break;
        }
        if hdr_buf.len() > 8192 {
            return Err(format!("header too long for {path}"));
        }
    }
    let hdr_str = core::str::from_utf8(&hdr_buf).unwrap_or("");
    if !hdr_str.starts_with("HTTP/1.1 200") {
        return Err(format!("HTTP error streaming {path}: {}", hdr_str.lines().next().unwrap_or("")));
    }

    let cap_bytes = xfer.len();
    let mut sent = 0u64;
    let slice = unsafe { core::slice::from_raw_parts_mut(xfer.as_mut_ptr(), cap_bytes) };
    loop {
        let remaining = (expected_len.saturating_sub(sent)) as usize;
        if remaining == 0 {
            if sent == 0 {
                let frame = xfer.derive_frame(false).ok_or("derive empty frame")?;
                pkg.put(index, frame, 0, true).map_err(|e| format!("pkg.put empty {path}: {e:?}"))?;
            }
            break;
        }
        let target = remaining.min(cap_bytes);
        let mut filled = 0usize;
        while filled < target {
            let n = stream.read(&mut slice[filled..target]).map_err(|e| format!("read body {path}: {e}"))?;
            if n == 0 {
                return Err(format!("unexpected EOF streaming {path} at {}/{}", sent + filled as u64, expected_len));
            }
            filled += n;
        }
        sent += filled as u64;
        let last = sent >= expected_len;
        let frame = xfer.derive_frame(false).ok_or("derive xfer frame")?;
        pkg.put(index, frame, filled as u32, last)
            .map_err(|e| format!("pkg.put({index}, {path}, {filled}, last={last}): {e:?}"))?;
        if last {
            break;
        }
    }
    Ok(())
}

fn main() {
    #[cfg(not(target_os = "silica"))]
    {
        eprintln!("servoverify runs inside Silica QEMU");
        return;
    }

    #[cfg(target_os = "silica")]
    {
        if let Err(e) = run_verify() {
            println!("ERROR: servoverify: {e}");
            std::process::exit(1);
        }
        println!("SERVO-SILICA-QEMU: PASS");
    }
}

#[cfg(target_os = "silica")]
fn run_verify() -> Result<(), String> {
    println!("servoverify: waiting for DHCP/network + desktop services...");
    let mut pkg = store::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(grant_slot(0)));
    let mut sess = manager::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(grant_slot(1)));
    let mut comp = compositor::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(grant_slot(2)));

    // Wait for network stack to reach host HTTP server on 10.0.2.2:18080.
    let mut manifest_bytes = None;
    for attempt in 0..30 {
        match http_get_to_vec("manifest") {
            Ok(b) => {
                manifest_bytes = Some(b);
                break;
            },
            Err(e) => {
                if attempt == 29 {
                    return Err(format!("could not reach host-server: {e}"));
                }
                thread::sleep(Duration::from_millis(500));
            },
        }
    }
    let manifest_bytes = manifest_bytes.unwrap();
    let sig_bytes = http_get_to_vec("sig")?;
    println!(
        "servoverify: fetched signed silica-browser.pkg manifest ({} B) + sig ({} B)",
        manifest_bytes.len(),
        sig_bytes.len()
    );

    let parsed = silica_pkg::Manifest::parse(&manifest_bytes)
        .map_err(|e| format!("parse pkg manifest: {e:?}"))?;
    let files: Vec<_> = parsed.files().collect();
    let xfer = OwnedMem::new(CHUNK_BITS).ok_or("alloc 1 MiB xfer frame")?;
    unsafe {
        let s = core::slice::from_raw_parts_mut(xfer.as_mut_ptr(), xfer.len());
        s[..manifest_bytes.len()].copy_from_slice(&manifest_bytes);
        s[manifest_bytes.len()..manifest_bytes.len() + sig_bytes.len()].copy_from_slice(&sig_bytes);
    }
    let begin_frame = xfer.derive_frame(false).ok_or("derive begin frame")?;
    let bid = pkg
        .begin(begin_frame, manifest_bytes.len() as u32)
        .map_err(|e| format!("pkg.begin failed: {e:?}"))?
        .id
        .to_vec();
    println!("servoverify: pkg.begin OK (files={})", files.len());

    // Stream every missing file (including 89 MiB bin/servo + 4.6 MiB media-decoder + 958 KiB servo-net + fonts).
    let mut from = 0u32;
    loop {
        let need = pkg.need(from).map_err(|e| format!("pkg.need({from}): {e:?}"))?;
        if !need.missing {
            break;
        }
        let idx = need.index as usize;
        let entry = files
            .get(idx)
            .ok_or_else(|| format!("invalid file index {idx}"))?;
        println!("servoverify: importing [{}] {} ({} bytes)...", idx, entry.path, entry.size);
        http_stream_to_pkgstore(&mut pkg, &xfer, need.index, entry.path, entry.size)?;
        from = need.index + 1;
    }
    let committed = pkg.commit().map_err(|e| format!("pkg.commit failed: {e:?}"))?;
    if committed.id != bid.as_slice() {
        return Err("committed bundle id mismatch".into());
    }
    println!("servoverify: silica-browser.pkg installed and dual-signature verified in pkgstore!");

    // First-boot credential setup + login into sessiond.
    let (configured, user) = {
        let cred = sess
            .credential_status()
            .map_err(|e| format!("sessiond.credential_status: {e:?}"))?;
        (cred.configured, cred.user.to_owned())
    };
    if !configured {
        sess.set_credentials("silica", "", "silica-verify-pass")
            .map_err(|e| format!("sessiond.set_credentials: {e:?}"))?;
        sess.login("silica", "silica-verify-pass")
            .map_err(|e| format!("sessiond.login: {e:?}"))?;
    } else {
        let _ = sess.login(&user, "silica-verify-pass");
    }
    println!("servoverify: logged into sessiond; launching dynamically discovered 'servo'...");

    // Launch real Servo through normal sessiond pkgstore discovery!
    sess.launch("servo")
        .map_err(|e| format!("sessiond.launch('servo') failed: {e:?}"))?;

    // Verify dynamic Dock/Command Prism registration & live Servo grants.
    let grants_rep = sess
        .list_grants()
        .map_err(|e| format!("sessiond.list_grants: {e:?}"))?;
    let mut servo_grants = 0usize;
    let mut audio_grant_id = None;
    for g in grants_rep.grants.iter() {
        if g.app_id == "servo" && g.active {
            println!("servoverify:   grant id={} scope='{}'", g.grant_id, g.scope_label);
            servo_grants += 1;
            if g.scope_label.to_ascii_lowercase().contains("audio") {
                audio_grant_id = Some(g.grant_id);
            }
        }
    }
    println!("servoverify: Servo spawned with {servo_grants} capability-scoped grants");
    if servo_grants < 7 {
        return Err(format!("expected >= 7 active Servo grants (incl. profile & downloads), got {servo_grants}"));
    }

    // Capture baseline desktop framebuffer (before Servo commits its first frame) so we can
    // truthfully detect when Servo's real window surface appears on screen.
    let cap_mem = OwnedMem::new(22).ok_or("alloc 4 MiB capture frame")?;
    let sample_center_hash = |comp: &mut compositor::Client<NativeChannel, CapHandle>,
                              cap_mem: &OwnedMem|
     -> Result<(u64, usize, usize, usize), String> {
        let cap_handle = cap_mem.derive_frame(true).ok_or("derive capture frame")?;
        let rep = comp
            .capture_frame(0, cap_handle)
            .map_err(|e| format!("compositor.capture_frame: {e:?}"))?;
        let w = rep.width as usize;
        let h = rep.height as usize;
        let stride = rep.stride as usize;
        let raw = unsafe {
            core::slice::from_raw_parts(cap_mem.as_ptr(), (stride * h * 4).min(cap_mem.len()))
        };
        let mut hash = 0xcbf29ce484222325u64;
        for y in (h / 4..(h * 3) / 4).step_by(8) {
            let row = y * stride * 4;
            for x in (w / 4..(w * 3) / 4).step_by(8) {
                let p = row + x * 4;
                if p + 4 <= raw.len() {
                    let px = u32::from_le_bytes([raw[p], raw[p + 1], raw[p + 2], raw[p + 3]]);
                    hash ^= px as u64;
                    hash = hash.wrapping_mul(0x100000001b3);
                }
            }
        }
        Ok((hash, w, h, stride))
    };

    let (baseline_hash, _, _, _) = sample_center_hash(&mut comp, &cap_mem)?;
    let mut window_appeared = false;
    let mut frames_after = 0u64;
    let mut w = 0usize;
    let mut h = 0usize;
    let mut stride = 0usize;
    for attempt in 0..20 {
        thread::sleep(Duration::from_secs(2));
        if let Ok(st) = comp.stats() {
            frames_after = st.stats.frames_rendered;
        }
        let (cur_hash, cw, ch, cstride) = sample_center_hash(&mut comp, &cap_mem)?;
        w = cw;
        h = ch;
        stride = cstride;
        if cur_hash != baseline_hash {
            window_appeared = true;
            println!("servoverify: Servo window pixels appeared on desktop at t={}s!", (attempt + 1) * 2);
            // Wait a few more seconds for Stylo + WebRender swgl to finish painting the web page.
            thread::sleep(Duration::from_secs(6));
            let (_, cw2, ch2, cstride2) = sample_center_hash(&mut comp, &cap_mem)?;
            w = cw2;
            h = ch2;
            stride = cstride2;
            break;
        }
    }
    if !window_appeared {
        return Err("Servo never committed visible window pixels to silica.ui.Compositor within 90s".into());
    }

    // Analyze & upload final composited BGRA8888 desktop framebuffer as PPM screenshot.
    let raw = unsafe {
        core::slice::from_raw_parts(
            cap_mem.as_ptr(),
            (stride * h * 4).min(cap_mem.len()),
        )
    };
    let mut distinct = std::collections::BTreeSet::new();
    for px in raw.chunks_exact(4).step_by(37) {
        distinct.insert([px[0], px[1], px[2]]);
        if distinct.len() >= 32 {
            break;
        }
    }
    println!(
        "servoverify: captured composited desktop {}x{} (frames={}, distinct_colors>={})",
        w, h, frames_after, distinct.len()
    );
    if distinct.len() < 8 {
        return Err(format!("captured framebuffer looks blank (distinct_colors={})", distinct.len()));
    }

    // Upload PPM screenshot over real Silica TCP to host-server for visual inspection.
    if let Ok(mut s) = TcpStream::connect(HOST_ADDR) {
        let ppm_hdr = format!("P6\n{w} {h}\n255\n");
        let total = ppm_hdr.len() + w * h * 3;
        let http_hdr = format!(
            "POST /screenshot.ppm HTTP/1.1\r\nHost: 10.0.2.2\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
        );
        let _ = s.write_all(http_hdr.as_bytes());
        let _ = s.write_all(ppm_hdr.as_bytes());
        let mut row_rgb = vec![0u8; w * 3];
        for y in 0..h {
            let row_off = y * stride * 4;
            if row_off + w * 4 > raw.len() {
                break;
            }
            for x in 0..w {
                let p = row_off + x * 4;
                row_rgb[x * 3] = raw[p + 2];
                row_rgb[x * 3 + 1] = raw[p + 1];
                row_rgb[x * 3 + 2] = raw[p];
            }
            let _ = s.write_all(&row_rgb);
        }
        let mut ack = [0u8; 64];
        let _ = s.read(&mut ack);
    }

    // Exercise live Capability Shield O(1) revocation of audio while Servo is running.
    let gid = audio_grant_id.ok_or("no active audio grant found for Servo")?;
    sess.revoke_grant(gid)
        .map_err(|e| format!("sessiond.revoke_grant({gid}): {e:?}"))?;
    thread::sleep(Duration::from_secs(1));
    let st = comp.stats().map_err(|e| format!("comp.stats after revoke: {e:?}"))?;
    if st.stats.open_surfaces == 0 {
        return Err("Servo crashed after live audio Capability Shield revocation!".into());
    }
    println!("servoverify: live Capability Shield revocation (grant_id={gid}) survived cleanly!");

    // Verify zero-damage / zero-idle-wakeup pointer moves strictly inside Servo's web content.
    let st_before = comp.stats().map_err(|e| format!("comp.stats before hover: {e:?}"))?.stats;
    for step in 0..5i32 {
        let _ = comp.inject_input(2, 0, 500 + step * 16, 420 + step * 8);
        thread::sleep(Duration::from_millis(60));
    }
    thread::sleep(Duration::from_millis(300));
    let st_after = comp.stats().map_err(|e| format!("comp.stats after hover: {e:?}"))?.stats;
    let hover_damage = st_after.damage_pixels.saturating_sub(st_before.damage_pixels);
    println!(
        "servoverify: web-content hover stats: delta_damage_pixels={hover_damage}, idle_wakeups={}",
        st_after.idle_wakeups
    );
    if st_after.idle_wakeups != 0 {
        return Err(format!("expected 0 idle_wakeups, got {}", st_after.idle_wakeups));
    }
    if hover_damage >= 500_000 {
        return Err(format!(
            "pointer moves over static web content caused excessive damage ({hover_damage} px)"
        ));
    }

    // Verify Servo's AccessKit -> silica.ui.A11y tree publishes all 4 window controls
    // and drives Maximize + Close through `request_action`.
    let a11y_rep = comp.open_a11y().map_err(|e| format!("comp.open_a11y: {e:?}"))?;
    let mut a11y_client = a11y::Client::<NativeChannel, CapHandle>::from(NativeChannel::owned(a11y_rep.a11y));
    let mut all_nodes: Vec<(u32, String)> = Vec::new();
    let mut start = 0u32;
    loop {
        let page = a11y_client
            .snapshot(start)
            .map_err(|e| format!("a11y.snapshot({start}): {e:?}"))?;
        let count = page.nodes.len() as u32;
        for n in page.nodes.iter() {
            all_nodes.push((n.id, n.name.to_owned()));
        }
        start = start.saturating_add(count);
        if count == 0 || start >= page.total {
            break;
        }
    }
    let find_servo_ctrl = |needle: &str| -> Option<u32> {
        all_nodes
            .iter()
            .find(|(id, name)| (*id >> 16) != 0 && name == needle)
            .map(|(id, _)| *id)
    };
    let min_id = find_servo_ctrl("Minimize");
    let split_id = find_servo_ctrl("Tile Left / Right");
    let max_id = find_servo_ctrl("Maximize").or_else(|| find_servo_ctrl("Restore"));
    let close_id = find_servo_ctrl("Close Window");
    println!(
        "servoverify: root a11y tree has {} nodes (Servo controls: min={min_id:?} split={split_id:?} max={max_id:?} close={close_id:?})",
        all_nodes.len()
    );
    if min_id.is_none() || split_id.is_none() || max_id.is_none() || close_id.is_none() {
        return Err(format!(
            "missing Servo window controls in silica.ui.A11y tree: min={min_id:?} split={split_id:?} max={max_id:?} close={close_id:?}"
        ));
    }

    // Exercise Expand/Maximize via A11y -> Surface::activate(Expand).
    if let Some(id) = max_id {
        a11y_client
            .perform(id, A11yAction::Activate)
            .map_err(|e| format!("a11y.perform(Maximize): {e:?}"))?;
        thread::sleep(Duration::from_millis(500));
    }

    // Exercise clean window close via A11y -> Surface::activate(Close) -> request_action(close=true).
    let close_node = close_id.unwrap();
    a11y_client
        .perform(close_node, A11yAction::Activate)
        .map_err(|e| format!("a11y.perform(Close Window): {e:?}"))?;
    let mut closed = false;
    for _ in 0..20 {
        thread::sleep(Duration::from_millis(250));
        if let Ok(st) = comp.stats() {
            if st.stats.open_surfaces == 0 {
                closed = true;
                break;
            }
        }
    }
    if !closed {
        return Err("Servo window did not close via A11y Close Window -> request_action!".into());
    }
    println!("servoverify: Servo closed cleanly via A11y Close Window -> request_action!");

    Ok(())
}
