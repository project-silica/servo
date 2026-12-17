//! Silica: windows are `silica.ui.Surface`s of the desktop compositor.
//!
//! - `event_loop`: one kernel wait for input, wakeups, finished frames and
//!   low memory; nothing is polled and nothing wakes an idle program.
//! - `window`: the surface, its window header (the one every Silica program
//!   wears, from the SDK) and its input. A program sees only what is below the
//!   header.
//! - `native`: the window a GPU driver presents to.

use std::fmt::{self, Display, Formatter};

use silica_sdk::native::{inspect_slot, CapHandle, NativeChannel};
use silica_sdk::pkg::app::SLOT_COMPOSITOR;
use silica_sdk::protocols::ui::compositor;
use smol_str::SmolStr;

use crate::dpi::{PhysicalPosition, PhysicalSize};
use crate::keyboard::Key;

pub(crate) use self::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy, OwnedDisplayHandle};
pub use self::window::Window;
pub(crate) use crate::cursor::{
    OnlyCursorImage as PlatformCustomCursor, OnlyCursorImageSource as PlatformCustomCursorSource,
};
pub(crate) use crate::icon::NoIcon as PlatformIcon;

mod event_loop;
mod keyboard;
mod native;
pub(crate) mod window;

/// The compositor grant, if this program was given one.
fn compositor_slot() -> Option<u64> {
    let slot = silica_sdk::native::grant_slot(SLOT_COMPOSITOR as u64);
    (slot != 0 && inspect_slot(slot).is_some()).then_some(slot)
}

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PlatformSpecificEventLoopAttributes {}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WindowId(u64);

impl WindowId {
    pub const fn dummy() -> Self {
        WindowId(0)
    }
}

impl From<WindowId> for u64 {
    fn from(id: WindowId) -> Self {
        id.0
    }
}

impl From<u64> for WindowId {
    fn from(raw: u64) -> Self {
        Self(raw)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DeviceId;

impl DeviceId {
    pub const fn dummy() -> Self {
        DeviceId
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PlatformSpecificWindowAttributes;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OsError {
    /// The program holds no `silica.ui.Compositor` capability.
    NoCompositorGrant,
    /// The compositor refused the window, or is gone.
    Refused,
    /// The program's event notification cannot be signalled.
    NoEvents,
}

impl Display for OsError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoCompositorGrant => "this program was not granted windows (`ui`)",
            Self::Refused => "the compositor refused the window",
            Self::NoEvents => "no capability slot is left for the event loop",
        })
    }
}

/// One output, as the compositor described it when asked.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct MonitorHandle {
    id: u32,
    primary: bool,
    position: (i32, i32),
    size: (u32, u32),
    refresh_mhz: u32,
    scale_pct: u32,
}

impl MonitorHandle {
    /// Every output there is, the primary one first.
    fn all() -> Vec<Self> {
        let Some(slot) = compositor_slot() else { return Vec::new() };
        let mut client = compositor::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(slot));
        let Ok(reply) = client.displays_v2() else { return Vec::new() };
        let mut all: Vec<Self> = reply
            .displays
            .iter()
            .map(|d| Self {
                id: d.id,
                primary: d.primary,
                position: (d.x, d.y),
                size: (d.width, d.height),
                refresh_mhz: d.refresh_mhz,
                scale_pct: d.scale_pct.clamp(100, 400),
            })
            .collect();
        all.sort_by_key(|m| !m.primary);
        all
    }

    pub fn name(&self) -> Option<String> {
        Some(format!("Display {}", self.id))
    }

    pub fn size(&self) -> PhysicalSize<u32> {
        self.size.into()
    }

    pub fn position(&self) -> PhysicalPosition<i32> {
        self.position.into()
    }

    pub fn scale_factor(&self) -> f64 {
        f64::from(self.scale_pct) / 100.0
    }

    pub fn refresh_rate_millihertz(&self) -> Option<u32> {
        (self.refresh_mhz != 0).then_some(self.refresh_mhz)
    }

    /// The mode the output is in; a program does not change it.
    pub fn video_modes(&self) -> impl Iterator<Item = VideoModeHandle> {
        std::iter::once(VideoModeHandle { monitor: self.clone() })
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct VideoModeHandle {
    monitor: MonitorHandle,
}

impl VideoModeHandle {
    pub fn size(&self) -> PhysicalSize<u32> {
        self.monitor.size()
    }

    pub fn bit_depth(&self) -> u16 {
        32
    }

    pub fn refresh_rate_millihertz(&self) -> u32 {
        self.monitor.refresh_mhz
    }

    pub fn monitor(&self) -> MonitorHandle {
        self.monitor.clone()
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct KeyEventExtra {
    pub key_without_modifiers: Key,
    pub text_with_all_modifiers: Option<SmolStr>,
}
