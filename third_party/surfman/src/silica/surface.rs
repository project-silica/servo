//! Native Silica EGL surface types.

use crate::base::egl::surface::{EGLBackedSurface, EGLSurfaceTexture};

use euclid::default::Size2D;
use std::marker::PhantomData;
use std::os::raw::c_void;

/// An EGL-backed GPU surface on Silica (generic or widget-backed FBO).
#[derive(Debug)]
pub struct Surface(pub(crate) EGLBackedSurface);

/// An OpenGL ES texture wrapping a generic `Surface` for cross-context sampling.
#[derive(Debug)]
pub struct SurfaceTexture(pub(crate) EGLSurfaceTexture);

/// Native Silica widget handle carrying surface dimensions and optional compositor handle.
#[derive(Clone, Debug)]
pub struct NativeWidget {
    /// Logical/backing size of the widget surface in pixels.
    pub size: Size2D<i32>,
    /// Optional raw Silica surface/buffer handle.
    pub raw: *mut c_void,
}

unsafe impl Send for NativeWidget {}
unsafe impl Sync for NativeWidget {}
unsafe impl Send for Surface {}

/// CPU view of pixel data for a locked surface.
pub struct SurfaceDataGuard<'a> {
    phantom: PhantomData<&'a ()>,
}
