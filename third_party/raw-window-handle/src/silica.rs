use core::ffi::c_void;
use core::ptr::NonNull;

use super::DisplayHandle;

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SilicaDisplayHandle {}

impl SilicaDisplayHandle {
    pub fn new() -> Self {
        Self {}
    }
}

impl DisplayHandle<'static> {
    pub fn silica() -> Self {
        unsafe { Self::borrow_raw(SilicaDisplayHandle::new().into()) }
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SilicaWindowHandle {
    pub window: NonNull<c_void>,
}

impl SilicaWindowHandle {
    pub fn new(window: NonNull<c_void>) -> Self {
        Self { window }
    }
}
