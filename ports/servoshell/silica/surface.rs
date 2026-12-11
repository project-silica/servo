/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica desktop compositor surface (`silica.ui.Compositor` v3 +
//! `silica.ui.Surface` v2) with zero-poll event ring and unified kernel
//! `Notification` wakeup for both compositor input and Servo's `EventLoopWaker`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use log::warn;
use servo::{Cursor as ServoCursor, EventLoopWaker};
use silica_native::{
    CapHandle, NativeChannel, ObjectType, OwnedMem, OwnedObject, WaitMode, grant_slot, rights,
    signal_notification, wait_notification,
};
use silica_protocols::ui::compositor::{self, SurfaceRole};
use silica_protocols::ui::events::{RECORD_SIZE, UiEvent};
use silica_protocols::ui::surface::{self, Cursor as SilicaCursor, Rect as SilicaRect};

/// Grant slot offset assigned by `sessiond` to `silica.ui.Compositor:surface`.
const SLOT_COMPOSITOR: u64 = 0;

/// Event ring geometry matching `compositor` (`silica_rt::ring` header + 128 x 16-byte records).
const EVENT_RING_BITS: u8 = 12; // 4 KiB
const EVENT_RING_CAPACITY: u32 = 128;
const EVENT_RING_MASK: u32 = EVENT_RING_CAPACITY - 1;
const RING_HEADER: usize = 64;
const RING_TAIL_OFF: usize = 0;
const RING_SLEEPING_OFF: usize = 4;
const RING_HEAD_OFF: usize = 32;

/// Notification badge bits multiplexed on the main thread's single wakeup `Notification`.
pub const WAKE_BADGE_EVENTS: u64 = 1 << 0;
pub const WAKE_BADGE_SERVO: u64 = 1 << 1;

/// `servo::EventLoopWaker` backed by a badged Silica kernel `Notification`.
pub struct SilicaEventLoopWaker {
    cap: Arc<CapHandle>,
}

impl SilicaEventLoopWaker {
    pub fn new(cap: CapHandle) -> Self {
        Self { cap: Arc::new(cap) }
    }
}

impl EventLoopWaker for SilicaEventLoopWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(Self {
            cap: Arc::clone(&self.cap),
        })
    }

    fn wake(&self) {
        let _ = signal_notification(self.cap.slot());
    }
}

/// Live Silica compositor window surface backed by a client-lent BGRA8888 `Frame`.
pub struct SilicaSurface {
    surface: surface::Client<NativeChannel, CapHandle>,
    pixel_mem: OwnedMem,
    pixel_bits: u8,
    event_ring: OwnedMem,
    event_head: u32,
    wake_note: Arc<OwnedObject>,
    width: u32,
    height: u32,
    screen_width: u32,
    screen_height: u32,
    dark_theme: bool,
    focused: bool,
    closed: bool,
    last_title: String,
    last_cursor: SilicaCursor,
}

impl SilicaSurface {
    /// Connect to `silica.ui.Compositor`, create a window surface, attach the
    /// 4 KiB input event ring, and lend the initial BGRA8888 pixel frame.
    pub fn connect(
        title: &str,
        app_id: &str,
        initial_width: u32,
        initial_height: u32,
    ) -> Result<(Self, SilicaEventLoopWaker), String> {
        let comp_ch = NativeChannel::new(grant_slot(SLOT_COMPOSITOR));
        let mut comp = compositor::Client::<NativeChannel, CapHandle>::from(comp_ch);

        // Query active primary display geometry.
        let (screen_width, screen_height) = match comp.displays() {
            Ok(rep) => {
                let primary = rep
                    .displays
                    .iter()
                    .find(|d| d.primary)
                    .or_else(|| rep.displays.iter().next());
                match primary {
                    Some(d) => (d.width.max(640), d.height.max(480)),
                    None => (1280, 800),
                }
            },
            Err(e) => {
                warn!("compositor.displays() failed: {e:?}");
                (1280, 800)
            },
        };

        let want_w = initial_width.clamp(320, screen_width);
        let want_h = initial_height.clamp(240, screen_height);

        let created = comp
            .create_surface(title, app_id, SurfaceRole::Normal, want_w, want_h)
            .map_err(|e| format!("create_surface failed: {e:?}"))?;
        let mut surface =
            surface::Client::<NativeChannel, CapHandle>::from(NativeChannel::owned(created.surface));

        let wake_note = Arc::new(
            OwnedObject::new(ObjectType::Notification, 0)
                .ok_or_else(|| "alloc wake notification failed".to_owned())?,
        );
        let event_note_cap = wake_note
            .derive(rights::WRITE, WAKE_BADGE_EVENTS)
            .ok_or_else(|| "derive event notification failed".to_owned())?;
        let servo_wake_cap = wake_note
            .derive(rights::WRITE, WAKE_BADGE_SERVO)
            .ok_or_else(|| "derive servo wake notification failed".to_owned())?;

        let event_ring = OwnedMem::new(EVENT_RING_BITS)
            .ok_or_else(|| "alloc 4 KiB event ring failed".to_owned())?;
        unsafe {
            core::ptr::write_bytes(event_ring.as_mut_ptr(), 0, event_ring.len());
        }
        let ring_cap = event_ring
            .derive_frame(true)
            .ok_or_else(|| "derive event ring cap failed".to_owned())?;

        let attached = surface
            .attach_events(ring_cap, event_note_cap)
            .map_err(|e| format!("attach_events failed: {e:?}"))?;
        let cfg = attached.configure;
        let width = cfg.width.max(320);
        let height = cfg.height.max(240);
        let dark_theme = cfg.dark_theme;
        let focused = cfg.focused;
        if cfg.serial != 0 {
            let _ = surface.ack_configure(cfg.serial);
        }

        let (pixel_mem, pixel_bits) = alloc_pixel_frame(width, height)?;
        let pixel_cap = pixel_mem
            .derive_frame(false)
            .ok_or_else(|| "derive pixel frame cap failed".to_owned())?;
        surface
            .attach(pixel_cap, width, height, width)
            .map_err(|e| format!("surface.attach failed: {e:?}"))?;

        let this = Self {
            surface,
            pixel_mem,
            pixel_bits,
            event_ring,
            event_head: 0,
            wake_note,
            width,
            height,
            screen_width,
            screen_height,
            dark_theme,
            focused,
            closed: cfg.closed,
            last_title: title.to_owned(),
            last_cursor: SilicaCursor::Default,
        };
        let waker = SilicaEventLoopWaker::new(servo_wake_cap);
        Ok((this, waker))
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn screen_size(&self) -> (u32, u32) {
        (self.screen_width, self.screen_height)
    }

    pub fn dark_theme(&self) -> bool {
        self.dark_theme
    }

    pub fn focused(&self) -> bool {
        self.focused
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn set_dark_theme(&mut self, dark: bool) {
        self.dark_theme = dark;
    }

    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    pub fn mark_closed(&mut self) {
        self.closed = true;
    }

    /// Mutable view of the BGRA8888 surface framebuffer (`width * height * 4` bytes).
    pub fn pixels_mut(&mut self) -> &mut [u8] {
        let len = (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4)
            .min(self.pixel_mem.len());
        unsafe { core::slice::from_raw_parts_mut(self.pixel_mem.as_mut_ptr(), len) }
    }

    /// Resize the client-lent pixel frame after receiving `UiEvent::Configure`.
    pub fn resize(&mut self, new_w: u32, new_h: u32) -> bool {
        let new_w = new_w.clamp(160, 3840);
        let new_h = new_h.clamp(120, 2160);
        if new_w == self.width && new_h == self.height {
            return false;
        }
        let needed_bits = frame_bits_for(new_w, new_h);
        if needed_bits > self.pixel_bits {
            let Ok((mem, bits)) = alloc_pixel_frame(new_w, new_h) else {
                warn!("failed to grow pixel frame to {new_w}x{new_h}");
                return false;
            };
            self.pixel_mem = mem;
            self.pixel_bits = bits;
        }
        let Some(cap) = self.pixel_mem.derive_frame(false) else {
            return false;
        };
        if let Err(e) = self.surface.attach(cap, new_w, new_h, new_w) {
            warn!("surface.attach({new_w}x{new_h}) failed: {e:?}");
            return false;
        }
        self.width = new_w;
        self.height = new_h;
        true
    }

    /// Present the full surface framebuffer to the compositor.
    pub fn commit_full(&mut self) {
        let damage = [SilicaRect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        }];
        if let Err(e) = self
            .surface
            .commit(silica_idl_rt::Array::new(&damage), None)
        {
            warn!("surface.commit failed: {e:?}");
        }
    }

    /// Update the window title displayed in Silica's desktop chrome and dock.
    pub fn set_title(&mut self, title: &str) {
        if self.last_title == title {
            return;
        }
        self.last_title.clear();
        self.last_title.push_str(title);
        let _ = self.surface.set_title(title, "org.servo.browser");
    }

    /// Update the desktop pointer cursor shape.
    pub fn set_cursor(&mut self, cursor: ServoCursor) {
        let mapped = match cursor {
            ServoCursor::Text | ServoCursor::VerticalText => SilicaCursor::Text,
            ServoCursor::Pointer => SilicaCursor::Pointer,
            ServoCursor::Grab => SilicaCursor::Grab,
            ServoCursor::Grabbing => SilicaCursor::Grabbing,
            ServoCursor::EResize | ServoCursor::WResize | ServoCursor::EwResize | ServoCursor::ColResize => {
                SilicaCursor::ResizeEw
            },
            ServoCursor::NResize | ServoCursor::SResize | ServoCursor::NsResize | ServoCursor::RowResize => {
                SilicaCursor::ResizeNs
            },
            ServoCursor::NwResize | ServoCursor::SeResize | ServoCursor::NwseResize => {
                SilicaCursor::ResizeNwse
            },
            ServoCursor::NeResize | ServoCursor::SwResize | ServoCursor::NeswResize => {
                SilicaCursor::ResizeNesw
            },
            ServoCursor::NotAllowed | ServoCursor::NoDrop => SilicaCursor::NotAllowed,
            _ => SilicaCursor::Default,
        };
        if mapped != self.last_cursor {
            self.last_cursor = mapped;
            let _ = self.surface.set_cursor(mapped);
        }
    }

    pub fn clipboard_set(&mut self, text: &str) {
        let truncated = if text.len() > 4096 {
            let mut end = 4096;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            &text[..end]
        } else {
            text
        };
        let _ = self.surface.clipboard_set(truncated);
    }

    pub fn clipboard_get(&mut self) -> Option<String> {
        self.surface.clipboard_get().ok().map(|r| r.text.to_owned())
    }

    /// Pop the next decoded `UiEvent` from the client-lent event ring without syscalls.
    pub fn pop_event(&mut self) -> Option<UiEvent> {
        loop {
            let tail = self.ring_word(RING_TAIL_OFF).load(Ordering::Acquire);
            let avail = tail.wrapping_sub(self.event_head);
            if avail == 0 {
                return None;
            }
            if avail > EVENT_RING_CAPACITY {
                // Ring overrun or peer reset; resynchronize to producer tail.
                self.event_head = tail;
                self.ring_word(RING_HEAD_OFF).store(self.event_head, Ordering::Release);
                return None;
            }
            let slot_off = RING_HEADER + ((self.event_head & EVENT_RING_MASK) as usize) * RECORD_SIZE;
            let mut raw = [0u8; RECORD_SIZE];
            unsafe {
                let src = self.event_ring.as_ptr().add(slot_off) as *const u64;
                let w0 = core::ptr::read_volatile(src);
                let w1 = core::ptr::read_volatile(src.add(1));
                raw[0..8].copy_from_slice(&w0.to_le_bytes());
                raw[8..16].copy_from_slice(&w1.to_le_bytes());
            }
            self.event_head = self.event_head.wrapping_add(1);
            self.ring_word(RING_HEAD_OFF).store(self.event_head, Ordering::Release);
            if let Some(ev) = UiEvent::decode(&raw) {
                return Some(ev);
            }
        }
    }

    /// Arm zero-idle-wakeup sleep on the event ring; returns `false` if an event
    /// raced in before sleep (caller should drain immediately instead of blocking).
    pub fn arm_sleep(&self) -> bool {
        self.ring_word(RING_SLEEPING_OFF).store(1, Ordering::SeqCst);
        core::sync::atomic::fence(Ordering::SeqCst);
        let tail = self.ring_word(RING_TAIL_OFF).load(Ordering::Acquire);
        if tail != self.event_head {
            self.ring_word(RING_SLEEPING_OFF).store(0, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// Block on the unified kernel `Notification` (compositor input OR Servo waker).
    pub fn wait_wake(&self, wait: WaitMode) -> Option<u64> {
        wait_notification(self.wake_note.slot(), wait)
    }

    fn ring_word(&self, offset: usize) -> &AtomicU32 {
        unsafe { &*(self.event_ring.as_ptr().add(offset) as *const AtomicU32) }
    }
}

fn frame_bits_for(width: u32, height: u32) -> u8 {
    let bytes = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4)
        .max(4096);
    let pow2 = bytes.next_power_of_two();
    (pow2.trailing_zeros() as u8).clamp(12, 26)
}

fn alloc_pixel_frame(width: u32, height: u32) -> Result<(OwnedMem, u8), String> {
    let bits = frame_bits_for(width, height);
    let mem = OwnedMem::new(bits)
        .ok_or_else(|| format!("alloc BGRA pixel frame (2^{bits} bytes) failed"))?;
    unsafe {
        core::ptr::write_bytes(mem.as_mut_ptr(), 0xFF, mem.len());
    }
    Ok((mem, bits))
}
