/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Servo's window on the Silica desktop: the SDK's `silica.ui.Surface`
//! client (`silica_sdk::NativeSurface`) plus what only a browser needs —
//! Servo's cursor shapes, its `EventLoopWaker`, its `RefreshDriver` paced to
//! `frame_done`, and a byte view of the frame being drawn.
//!
//! Everything protocol-level is the SDK's, shared with every native app:
//! the event ring (`silica_shm::ring`), configure and ack, two client-lent
//! buffers drawn alternately so a half-drawn frame is never shown,
//! release-before-grow resizing, and learning compositor loss from the
//! kernel. The program sleeps on its one notification (`slots::EVENTS`):
//! bit 0 when `sessiond` brings a new compositor up, bit 16 when surface
//! events are queued, bit 17 when a paced frame is composited (`SIG_FRAME_DONE`),
//! and [`WAKE_BADGE_SERVO`] when Servo wakes its loop.

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use servo::{Cursor as ServoCursor, EventLoopWaker, RefreshDriver};
use silica_native::{
    CapHandle, WaitMode, grant_slot, rights, signal_notification, slots, wait_notification,
};
use silica_protocols::ui::compositor::SurfaceRole;
use silica_protocols::ui::events::UiEvent;
use silica_protocols::ui::surface::{Cursor as SilicaCursor, Rect as WireRect};
use silica_sdk::pkg::app::SLOT_COMPOSITOR;
use silica_sdk::surface::{SIG_COMPOSITOR_RESTART, SIG_FRAME_DONE, SurfaceSpec};
use silica_sdk::{HeaderControl, Lost, NativeSurface, Tile};

/// Bit Servo's `EventLoopWaker` raises on `slots::EVENTS` (bits from 32 up
/// are the program's own; the parent's and the SDK's are below).
pub const WAKE_BADGE_SERVO: u64 = 1 << 32;

/// Smallest window the browser chrome lays out in.
const MIN_WIDTH: u32 = 320;
const MIN_HEIGHT: u32 = 240;

/// `servo::EventLoopWaker` signalling the program's own notification.
pub struct SilicaEventLoopWaker {
    cap: Arc<CapHandle>,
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

/// `servo::RefreshDriver` paced to the compositor's `frame_done` notification
/// (`SIG_FRAME_DONE`).
///
/// When a frame is already in flight with the compositor, observers wait until
/// `on_frame_done()` fires. When idle (no frame in flight), observing wakes the
/// main loop once so a new frame begins immediately without polling.
pub struct SilicaRefreshDriver {
    waker: Box<dyn EventLoopWaker>,
    callbacks: RefCell<Vec<Box<dyn Fn() + Send>>>,
    frame_in_flight: Cell<bool>,
}

impl SilicaRefreshDriver {
    pub fn new(waker: Box<dyn EventLoopWaker>) -> Self {
        Self {
            waker,
            callbacks: RefCell::new(Vec::new()),
            frame_in_flight: Cell::new(false),
        }
    }

    /// Mark that a paced `commit` is awaiting `SIG_FRAME_DONE` from the compositor.
    pub fn mark_frame_in_flight(&self) {
        self.frame_in_flight.set(true);
    }

    /// Fire all queued observers (called on `SIG_FRAME_DONE` or when idle).
    pub fn notify_frame_ready(&self) {
        self.frame_in_flight.set(false);
        let cbs: Vec<_> = self.callbacks.borrow_mut().drain(..).collect();
        for cb in cbs {
            cb();
        }
    }

    /// Whether observers are waiting while no frame is in flight (idle tick).
    pub fn flush_if_idle(&self) {
        if !self.frame_in_flight.get() && !self.callbacks.borrow().is_empty() {
            self.notify_frame_ready();
        }
    }
}

impl RefreshDriver for SilicaRefreshDriver {
    fn observe_next_frame(&self, new_start_frame_callback: Box<dyn Fn() + Send + 'static>) {
        self.callbacks.borrow_mut().push(new_start_frame_callback);
        if !self.frame_in_flight.get() {
            self.waker.wake();
        }
    }
}

/// What woke the event loop.
#[derive(Clone, Copy, Debug, Default)]
pub struct Wake {
    /// A new compositor is up: connect to it again.
    pub compositor_restarted: bool,
    /// The compositor finished scanning out the last paced commit.
    pub frame_done: bool,
}

/// Servo's window surface.
pub struct SilicaSurface {
    inner: NativeSurface,
    a11y_ep: Option<u64>,
    screen_width: u32,
    screen_height: u32,
    closed: bool,
}

impl SilicaSurface {
    /// Connect to the compositor granted at `SLOT_COMPOSITOR`, create a
    /// window, register `a11y_ep` if provided, and return it with the waker
    /// Servo signals.
    pub fn connect(
        title: &str,
        app_id: &str,
        initial_width: u32,
        initial_height: u32,
        a11y_ep: Option<u64>,
    ) -> Result<(Self, SilicaEventLoopWaker), String> {
        let cap = CapHandle::derive(slots::EVENTS, rights::WRITE, WAKE_BADGE_SERVO)
            .ok_or_else(|| "no EVENTS notification to wake on".to_owned())?;
        let waker = SilicaEventLoopWaker { cap: Arc::new(cap) };
        let spec = SurfaceSpec {
            title: title.to_owned(),
            app_id: app_id.to_owned(),
            role: SurfaceRole::Normal,
            min_width: MIN_WIDTH,
            min_height: MIN_HEIGHT,
            glass_height: 0,
        };
        let mut inner = NativeSurface::on(
            grant_slot(SLOT_COMPOSITOR),
            spec,
            initial_width,
            initial_height,
        );
        let (screen_width, screen_height) = match inner.compositor().displays() {
            Ok(rep) => rep
                .displays
                .iter()
                .find(|d| d.primary)
                .or_else(|| rep.displays.iter().next())
                .map(|d| (d.width, d.height))
                .unwrap_or((initial_width, initial_height)),
            Err(e) => return Err(format!("compositor.displays failed: {e:?}")),
        };
        if !inner.connect(a11y_ep) {
            return Err(format!("compositor refused the surface ({:?})", inner.lost()));
        }
        Ok((
            Self {
                inner,
                a11y_ep,
                screen_width,
                screen_height,
                closed: false,
            },
            waker,
        ))
    }

    /// Derive a fresh `SilicaEventLoopWaker` before connecting (for background threads like A11y).
    pub fn mint_waker() -> Result<SilicaEventLoopWaker, String> {
        let cap = CapHandle::derive(slots::EVENTS, rights::WRITE, WAKE_BADGE_SERVO)
            .ok_or_else(|| "no EVENTS notification to wake on".to_owned())?;
        Ok(SilicaEventLoopWaker { cap: Arc::new(cap) })
    }

    pub fn width(&self) -> u32 {
        self.inner.width()
    }

    pub fn height(&self) -> u32 {
        self.inner.height()
    }

    pub fn scale_factor(&self) -> f32 {
        self.inner.scale_factor()
    }

    pub fn screen_size(&self) -> (u32, u32) {
        (self.screen_width, self.screen_height)
    }

    pub fn dark_theme(&self) -> bool {
        self.inner.dark_theme()
    }

    pub fn focused(&self) -> bool {
        self.inner.focused()
    }

    /// The tile the window holds (its last accepted configure or control).
    pub fn tile(&self) -> Tile {
        self.inner.tile()
    }

    /// Carry out a window control from the browser's own header; `Close`
    /// is the caller's to finish (the browser exits either way).
    pub fn activate(&mut self, control: HeaderControl) -> Option<Tile> {
        self.inner.activate(control)
    }

    /// Declare surface-local frosted-glass backdrop rectangles (e.g. tab strip).
    pub fn set_glass_regions(&mut self, regions: &[WireRect]) {
        self.inner.set_glass_regions(regions);
    }

    /// Whether the window was closed, or its surface revoked: the browser exits.
    pub fn is_closed(&self) -> bool {
        self.closed || self.inner.lost() == Some(Lost::Revoked)
    }

    pub fn mark_closed(&mut self) {
        self.closed = true;
    }

    /// Connect to the new compositor after a restart, preserving the A11y endpoint.
    pub fn reconnect(&mut self) -> bool {
        self.inner.connect(self.a11y_ep)
    }

    /// Drain queued events; configure, focus, theme, and scale are already applied,
    /// and a `Configure` carries the size of the buffers now attached.
    pub fn poll_events(&mut self, out: &mut Vec<UiEvent>) {
        self.inner.poll_events(out);
    }

    /// Sleep until the compositor, `sessiond`, `frame_done`, or Servo signals.
    pub fn wait_events() -> Wake {
        let bits = wait_notification(slots::EVENTS, WaitMode::Forever).unwrap_or(0);
        Wake {
            compositor_restarted: bits & SIG_COMPOSITOR_RESTART != 0,
            frame_done: bits & SIG_FRAME_DONE != 0,
        }
    }

    /// Sleep until the compositor, `sessiond`, `frame_done`, or Servo signals.
    pub fn wait(&self) -> Wake {
        Self::wait_events()
    }

    /// The frame being drawn (the one the compositor is not showing).
    pub fn frame_mut(&mut self) -> Option<Frame<'_>> {
        let (words, width, height) = self.inner.frame()?;
        Some(Frame { words, width, height })
    }

    /// Show the frame drawn since the last commit with explicit damage rects
    /// and a `SIG_FRAME_DONE` notification for vsync pacing.
    pub fn commit_damage_paced(&mut self, damage: &[WireRect]) -> bool {
        self.inner.commit_paced(damage, SIG_FRAME_DONE)
    }

    /// Update the window title shown in the header and Dock.
    pub fn set_title(&mut self, title: &str) {
        self.inner.set_title(title);
    }

    /// Update the desktop pointer cursor shape.
    pub fn set_cursor(&mut self, cursor: ServoCursor) {
        let mapped = match cursor {
            ServoCursor::Text | ServoCursor::VerticalText => SilicaCursor::Text,
            ServoCursor::Pointer => SilicaCursor::Pointer,
            ServoCursor::Grab => SilicaCursor::Grab,
            ServoCursor::Grabbing => SilicaCursor::Grabbing,
            ServoCursor::EResize
            | ServoCursor::WResize
            | ServoCursor::EwResize
            | ServoCursor::ColResize => SilicaCursor::ResizeEw,
            ServoCursor::NResize
            | ServoCursor::SResize
            | ServoCursor::NsResize
            | ServoCursor::RowResize => SilicaCursor::ResizeNs,
            ServoCursor::NwResize | ServoCursor::SeResize | ServoCursor::NwseResize => {
                SilicaCursor::ResizeNwse
            },
            ServoCursor::NeResize | ServoCursor::SwResize | ServoCursor::NeswResize => {
                SilicaCursor::ResizeNesw
            },
            ServoCursor::NotAllowed | ServoCursor::NoDrop => SilicaCursor::NotAllowed,
            _ => SilicaCursor::Default,
        };
        self.inner.set_cursor(mapped);
    }

    /// Copy text to the desktop clipboard. Text over the protocol's 4 KiB
    /// limit is refused whole by the SDK (a cut copy would paste something
    /// the user never selected).
    pub fn clipboard_set(&mut self, text: &str) -> bool {
        self.inner.clipboard_set(text)
    }

    pub fn clipboard_get(&mut self) -> Option<String> {
        self.inner.clipboard_get()
    }
}

/// The BGRA8888 buffer a frame is drawn into, `width` words per row.
pub struct Frame<'a> {
    pub words: &'a mut [u32],
    pub width: u32,
    pub height: u32,
}

impl<'a> Frame<'a> {
    /// The same pixels as bytes (B, G, R, A), `width * 4` per row.
    pub fn into_bytes(self) -> &'a mut [u8] {
        let len = self.words.len() * 4;
        // SAFETY: `words` is a live, exclusively borrowed `[u32]` that this
        // consumes; a `u8` view of its bytes has no alignment requirement and
        // keeps the same lifetime, so the two views never coexist.
        unsafe { core::slice::from_raw_parts_mut(self.words.as_mut_ptr().cast::<u8>(), len) }
    }
}
