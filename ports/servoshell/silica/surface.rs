/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Servo's window on the Silica desktop: the SDK's `silica.ui.Surface`
//! client (`silica_sdk::NativeSurface`) plus what only a browser needs —
//! Servo's cursor shapes, its `EventLoopWaker`, and a byte view of the
//! frame being drawn.
//!
//! Everything protocol-level is the SDK's, shared with every native app:
//! the event ring (`silica_shm::ring`), configure and ack, two client-lent
//! buffers drawn alternately so a half-drawn frame is never shown,
//! release-before-grow resizing, and learning compositor loss from the
//! kernel. The program sleeps on its one notification (`slots::EVENTS`):
//! bit 0 when `sessiond` brings a new compositor up, bit 16 when surface
//! events are queued, and [`WAKE_BADGE_SERVO`] when Servo wakes its loop.

use std::sync::Arc;

use servo::{Cursor as ServoCursor, EventLoopWaker};
use silica_native::{CapHandle, WaitMode, grant_slot, rights, signal_notification, slots, wait_notification};
use silica_protocols::ui::compositor::SurfaceRole;
use silica_protocols::ui::events::UiEvent;
use silica_protocols::ui::surface::Cursor as SilicaCursor;
use silica_sdk::pkg::app::SLOT_COMPOSITOR;
use silica_sdk::surface::{SIG_COMPOSITOR_RESTART, SurfaceSpec};
use silica_sdk::{Lost, NativeSurface};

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

/// What woke the event loop.
#[derive(Clone, Copy, Debug, Default)]
pub struct Wake {
    /// A new compositor is up: connect to it again.
    pub compositor_restarted: bool,
}

/// Servo's window surface.
pub struct SilicaSurface {
    inner: NativeSurface,
    screen_width: u32,
    screen_height: u32,
    closed: bool,
}

impl SilicaSurface {
    /// Connect to the compositor granted at `SLOT_COMPOSITOR`, create a
    /// window, and return it with the waker Servo signals.
    pub fn connect(
        title: &str,
        app_id: &str,
        initial_width: u32,
        initial_height: u32,
    ) -> Result<(Self, SilicaEventLoopWaker), String> {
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
        if !inner.connect(None) {
            return Err(format!("compositor refused the surface ({:?})", inner.lost()));
        }
        let cap = CapHandle::derive(slots::EVENTS, rights::WRITE, WAKE_BADGE_SERVO)
            .ok_or_else(|| "no EVENTS notification to wake on".to_owned())?;
        let waker = SilicaEventLoopWaker { cap: Arc::new(cap) };
        Ok((
            Self {
                inner,
                screen_width,
                screen_height,
                closed: false,
            },
            waker,
        ))
    }

    pub fn width(&self) -> u32 {
        self.inner.width()
    }

    pub fn height(&self) -> u32 {
        self.inner.height()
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

    /// Whether the window was closed, or its surface revoked: the browser exits.
    pub fn is_closed(&self) -> bool {
        self.closed || self.inner.lost() == Some(Lost::Revoked)
    }

    pub fn mark_closed(&mut self) {
        self.closed = true;
    }

    /// Connect to the new compositor after a restart.
    pub fn reconnect(&mut self) -> bool {
        self.inner.connect(None)
    }

    /// Drain queued events; configure, focus and theme are already applied,
    /// and a `Configure` carries the size of the buffers now attached.
    pub fn poll_events(&mut self, out: &mut Vec<UiEvent>) {
        self.inner.poll_events(out);
    }

    /// Sleep until the compositor, `sessiond` or Servo signals.
    pub fn wait(&self) -> Wake {
        let bits = wait_notification(slots::EVENTS, WaitMode::Forever).unwrap_or(0);
        Wake {
            compositor_restarted: bits & SIG_COMPOSITOR_RESTART != 0,
        }
    }

    /// The frame being drawn (the one the compositor is not showing).
    pub fn frame_mut(&mut self) -> Option<Frame<'_>> {
        let (words, width, height) = self.inner.frame()?;
        Some(Frame { words, width, height })
    }

    /// Show the frame drawn since the last commit.
    pub fn commit_full(&mut self) {
        self.inner.commit(&[]);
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
            ServoCursor::EResize |
            ServoCursor::WResize |
            ServoCursor::EwResize |
            ServoCursor::ColResize => SilicaCursor::ResizeEw,
            ServoCursor::NResize |
            ServoCursor::SResize |
            ServoCursor::NsResize |
            ServoCursor::RowResize => SilicaCursor::ResizeNs,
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
    /// limit is not copied (a truncated copy would paste something the
    /// user never selected).
    pub fn clipboard_set(&mut self, text: &str) -> bool {
        text.len() <= 4096 && self.inner.clipboard_set(text)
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
