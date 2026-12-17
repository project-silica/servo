use core::ffi::c_void;
use core::ptr::NonNull;

use super::DisplayHandle;

/// Raw display handle for Silica.
///
/// A program reaches the compositor through a capability it was granted, so
/// there is no connection to name.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SilicaDisplayHandle {}

impl SilicaDisplayHandle {
    /// Create a new empty display handle.
    ///
    ///
    /// # Example
    ///
    /// ```
    /// # use raw_window_handle::SilicaDisplayHandle;
    /// let handle = SilicaDisplayHandle::new();
    /// ```
    pub fn new() -> Self {
        Self {}
    }
}

impl DisplayHandle<'static> {
    /// Create a Silica display handle.
    ///
    /// As no data is borrowed by this handle, it is completely safe to create. This function
    /// may be useful to windowing framework implementations that want to avoid unsafe code.
    ///
    /// # Example
    ///
    /// ```
    /// # use raw_window_handle::{DisplayHandle, HasDisplayHandle};
    /// # fn do_something(rwh: impl HasDisplayHandle) { let _ = rwh; }
    /// let handle = DisplayHandle::silica();
    /// do_something(handle);
    /// ```
    pub fn silica() -> Self {
        // SAFETY: No data is borrowed.
        unsafe { Self::borrow_raw(SilicaDisplayHandle::new().into()) }
    }
}

/// Raw window handle for Silica.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SilicaWindowHandle {
    /// A pointer to a `silica_window_t` (`silica_window.h`), the
    /// `EGLNativeWindowType` of Silica's EGL.
    pub window: NonNull<c_void>,
}

impl SilicaWindowHandle {
    /// Create a new handle to a window.
    ///
    ///
    /// # Example
    ///
    /// ```
    /// # use core::ptr::NonNull;
    /// # use raw_window_handle::SilicaWindowHandle;
    /// # type Window = ();
    /// #
    /// let window: NonNull<Window>;
    /// # window = NonNull::from(&());
    /// let handle = SilicaWindowHandle::new(window.cast());
    /// ```
    pub fn new(window: NonNull<c_void>) -> Self {
        Self { window }
    }
}
