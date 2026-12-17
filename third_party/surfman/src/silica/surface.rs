//! Native Silica EGL surface types.

use crate::base::egl::surface::{EGLBackedSurface, EGLSurfaceTexture};

use euclid::default::Size2D;
use std::marker::PhantomData;
use std::os::raw::c_void;

/// An EGL-backed GPU surface on Silica: a texture, or a window's images.
#[derive(Debug)]
pub struct Surface(pub(crate) EGLBackedSurface);

/// An OpenGL ES texture wrapping a generic `Surface` for cross-context sampling.
#[derive(Debug)]
pub struct SurfaceTexture(pub(crate) EGLSurfaceTexture);

/// A window on Silica.
#[derive(Clone, Debug)]
pub struct NativeWidget {
    /// Size of the window's picture in pixels.
    pub(crate) size: Size2D<i32>,
    /// The `silica_window_t` the window's toolkit provides.
    pub(crate) window: *mut c_void,
}

unsafe impl Send for Surface {}

/// CPU view of pixel data for a locked surface.
pub struct SurfaceDataGuard<'a> {
    phantom: PhantomData<&'a ()>,
}
