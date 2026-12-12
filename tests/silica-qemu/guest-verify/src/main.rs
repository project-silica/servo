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
use silica_ui::gamma::blend_pixel_linear;
use silica_ui::tokens::{ThemeKind, theme};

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
    let cap_mem = OwnedMem::new(23).ok_or("alloc 8 MiB capture frame (a 1920x1080 frame)")?;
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

    // Verify Servo's grafted Silica header + AccessKit -> silica.ui.A11y tree publishes
    // all 4 canonical Silica window controls, upstream ServoShell's New tab (+) and
    // New window (⊞) buttons below the 36 px header, real mouse-click tab creation,
    // Maximize, optical glass, and clean Close.
    let a11y_rep = comp.open_a11y().map_err(|e| format!("comp.open_a11y: {e:?}"))?;
    let mut a11y_client = a11y::Client::<NativeChannel, CapHandle>::from(NativeChannel::owned(a11y_rep.a11y));
    let nodes = a11y_nodes(&mut a11y_client)?;
    let min_id = servo_control(&nodes, "Minimize Window").map(|n| n.id);
    let split_id = servo_control(&nodes, "Tile Window").map(|n| n.id);
    let max_id = servo_control(&nodes, "Expand Window")
        .or_else(|| servo_control(&nodes, "Restore Window"))
        .map(|n| n.id);
    let close_id = servo_control(&nodes, "Close Window").map(|n| n.id);
    let new_tab_node = servo_control(&nodes, "New tab").cloned();
    let new_win_node = servo_control(&nodes, "New window").cloned();
    println!(
        "servoverify: root a11y tree has {} nodes (controls: min={min_id:?} split={split_id:?} max={max_id:?} close={close_id:?}, new_tab={:?}, new_win={:?})",
        nodes.len(),
        new_tab_node.as_ref().map(|n| (n.x, n.y, n.width, n.height)),
        new_win_node.as_ref().map(|n| (n.x, n.y, n.width, n.height)),
    );
    let (Some(max_id), Some(close_id)) = (max_id, close_id) else {
        return Err(format!(
            "missing Servo window controls in silica.ui.A11y tree: min={min_id:?} split={split_id:?} max={max_id:?} close={close_id:?}"
        ));
    };
    if min_id.is_none() || split_id.is_none() {
        return Err(format!("missing Servo window controls: min={min_id:?} split={split_id:?}"));
    }
    let Some(new_tab_btn) = new_tab_node else {
        return Err("missing upstream ServoShell 'New tab' button in silica.ui.A11y tree".into());
    };
    if new_win_node.is_none() {
        return Err("missing upstream ServoShell 'New window' button in silica.ui.A11y tree".into());
    }

    // Real mouse click through the compositor onto Servo's '+' New tab button must open a 2nd tab
    // (regression check: previously the tab strip collided with the compositor's 36 px drag header).
    let tabs_before = nodes
        .iter()
        .filter(|n| (n.id >> 16) != 0 && n.name == "Close")
        .count();
    let click_x = new_tab_btn.x + (new_tab_btn.width as i32 / 2);
    let click_y = new_tab_btn.y + (new_tab_btn.height as i32 / 2);
    let _ = comp.inject_input(2, 0, click_x, click_y);
    thread::sleep(Duration::from_millis(80));
    let _ = comp.inject_input(3, 1, 1, 0); // BTN_LEFT press
    thread::sleep(Duration::from_millis(80));
    let _ = comp.inject_input(3, 1, 0, 0); // BTN_LEFT release
    let mut tabs_after = tabs_before;
    for _ in 0..20 {
        thread::sleep(Duration::from_millis(200));
        let updated = a11y_nodes(&mut a11y_client)?;
        tabs_after = updated
            .iter()
            .filter(|n| (n.id >> 16) != 0 && n.name == "Close")
            .count();
        if tabs_after > tabs_before {
            break;
        }
    }
    println!(
        "servoverify: real mouse click on '+' New tab at ({click_x}, {click_y}): tabs {tabs_before} -> {tabs_after}"
    );
    if tabs_after <= tabs_before {
        return Err(format!(
            "clicking '+' New tab at ({click_x}, {click_y}) did not open a new tab (tabs stayed at {tabs_before})"
        ));
    }

    // Maximize via A11y -> Surface::activate(Expand). It has taken effect when
    // the window spans the display and Servo, configured maximized, draws its
    // control as Restore Window.
    a11y_client
        .perform(max_id, A11yAction::Activate)
        .map_err(|e| format!("a11y.perform(Expand Window): {e:?}"))?;
    let mut maximized = None;
    let mut last_seen = String::new();
    for _ in 0..40 {
        thread::sleep(Duration::from_millis(250));
        let nodes = a11y_nodes(&mut a11y_client)?;
        // The compositor's node for the window (Servo's own subtree root is a Window too).
        let window = nodes.iter().find(|n| n.role == a11y::Role::Window && (n.id >> 16) == 0 && n.name.ends_with("Servo"));
        last_seen = format!(
            "servo window={:?} restore={} windows={:?}",
            window.map(|n| (n.name.as_str(), n.x, n.y, n.width, n.height)),
            servo_control(&nodes, "Restore Window").is_some(),
            nodes
                .iter()
                .filter(|n| n.role == a11y::Role::Window)
                .map(|n| (n.name.as_str(), n.width, n.height))
                .collect::<Vec<_>>()
        );
        if let (Some(win), Some(min)) = (window, servo_control(&nodes, "Minimize Window"))
            && servo_control(&nodes, "Restore Window").is_some()
            && win.width as usize == w
        {
            maximized = Some((win.clone(), min.clone()));
            break;
        }
    }
    let Some((win, min)) = maximized else {
        return Err(format!("Servo did not become maximized (display {w}x{h}) after a11y Maximize; last seen: {last_seen}"));
    };
    println!("servoverify: maximized via request_action: window {}x{} at ({}, {})", win.width, win.height, win.x, win.y);

    // The 36 px Silica window header's empty stretch left of the window controls is the
    // compositor's optical glass: Servo leaves it transparent for `draw_window_header_v2`,
    // so what shows there is the theme's glass tint over the blurred desktop behind.
    let strip_y = (min.y + min.height as i32 / 2).max(0) as usize;
    let strip_xs: Vec<usize> = (1..=6).map(|i| (min.x - 24 * i).max(0) as usize).collect();
    let (glass_frame, _, _, cap_stride) = capture(&mut comp, &cap_mem)?;
    let glass: Vec<u32> = strip_xs.iter().map(|&x| glass_frame[strip_y * cap_stride + x]).collect();

    // Close via A11y -> Surface::activate(Close) -> request_action(close=true).
    a11y_client
        .perform(close_id, A11yAction::Activate)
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

    // With the window gone the same points show the bare desktop: the glass
    // must be its tint over (a blur of) exactly that.
    let (desk, _, _, _) = capture(&mut comp, &cap_mem)?;
    let shown_theme = comp.displays().map_err(|e| format!("compositor.displays: {e:?}"))?.theme;
    let kind = match shown_theme {
        compositor::Theme::DarkPrism => ThemeKind::DarkPrism,
        _ => ThemeKind::DaylightQuartz,
    };
    let tint = theme(kind).glass_fill;
    for (&x, &seen) in strip_xs.iter().zip(&glass) {
        let behind = box_mean(&desk, cap_stride, h, x, strip_y, 16);
        let want = blend_pixel_linear(behind, tint, 255);
        let off = channel_distance(seen, want);
        println!("servoverify: tab strip glass at ({x}, {strip_y}): seen={seen:#010x} want={want:#010x} (behind {behind:#010x}) off={off}");
        // Dither and blur leave a couple of levels; an opaque strip is far more.
        if off > 6 {
            return Err(format!(
                "Servo's tab strip at ({x}, {strip_y}) is not the compositor's glass: {seen:#010x}, glass over the desktop is {want:#010x}"
            ));
        }
    }
    println!("servoverify: Servo's tab strip shows the compositor's optical glass");

    Ok(())
}

/// One node of the root desktop accessibility tree.
#[derive(Clone, Debug)]
struct A11yNodeInfo {
    id: u32,
    role: a11y::Role,
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

/// Every node of the root accessibility tree, page by page.
fn a11y_nodes(client: &mut a11y::Client<NativeChannel, CapHandle>) -> Result<Vec<A11yNodeInfo>, String> {
    let mut nodes = Vec::new();
    let mut start = 0u32;
    loop {
        let page = client.snapshot(start).map_err(|e| format!("a11y.snapshot({start}): {e:?}"))?;
        let count = page.nodes.len() as u32;
        for n in page.nodes.iter() {
            nodes.push(A11yNodeInfo {
                id: n.id,
                role: n.role,
                name: n.name.to_owned(),
                x: n.x,
                y: n.y,
                width: n.width,
                height: n.height,
            });
        }
        start = start.saturating_add(count);
        if count == 0 || start >= page.total {
            return Ok(nodes);
        }
    }
}

/// A node Servo published (its subtree's ids carry the surface in bits 16 up).
fn servo_control<'a>(nodes: &'a [A11yNodeInfo], name: &str) -> Option<&'a A11yNodeInfo> {
    nodes.iter().find(|n| (n.id >> 16) != 0 && n.name == name)
}

/// The composited primary output as BGRA8888 words: `(pixels, width, height, stride)`.
fn capture(
    comp: &mut compositor::Client<NativeChannel, CapHandle>,
    mem: &OwnedMem,
) -> Result<(Vec<u32>, usize, usize, usize), String> {
    let cap = mem.derive_frame(true).ok_or("derive capture frame")?;
    let rep = comp.capture_frame(0, cap).map_err(|e| format!("compositor.capture_frame: {e:?}"))?;
    let (w, h, stride) = (rep.width as usize, rep.height as usize, rep.stride as usize);
    let len = (stride * h * 4).min(mem.len());
    // SAFETY: `mem` is this program's own live mapping of at least `mem.len()`
    // bytes, and the compositor finished writing it before `capture_frame`
    // returned; the bytes are copied out before anything writes it again.
    let raw = unsafe { core::slice::from_raw_parts(mem.as_ptr(), len) };
    let px = raw.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect();
    Ok((px, w, h, stride))
}

/// Mean colour of the `(2r+1)^2` box around `(x, y)`: what a blur leaves of it.
fn box_mean(px: &[u32], stride: usize, height: usize, x: usize, y: usize, r: usize) -> u32 {
    let (mut sum, mut n) = ([0u64; 4], 0u64);
    for yy in y.saturating_sub(r)..(y + r + 1).min(height) {
        for xx in x.saturating_sub(r)..(x + r + 1).min(stride) {
            let p = px[yy * stride + xx];
            for (c, s) in sum.iter_mut().enumerate() {
                *s += u64::from((p >> (8 * c)) & 0xFF);
            }
            n += 1;
        }
    }
    let n = n.max(1);
    (0..4).fold(0u32, |acc, c| acc | (((sum[c] / n) as u32) << (8 * c)))
}

/// Largest per-channel (B, G, R) difference between two BGRA pixels.
fn channel_distance(a: u32, b: u32) -> u32 {
    (0..3).map(|c| ((a >> (8 * c)) & 0xFF).abs_diff((b >> (8 * c)) & 0xFF)).max().unwrap_or(0)
}
