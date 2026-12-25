use crate::base::egl::surface::{EGLBackedSurface, EGLSurfaceTexture};

use euclid::default::Size2D;
use std::marker::PhantomData;
use std::os::raw::c_void;

#[derive(Debug)]
pub struct Surface(pub(crate) EGLBackedSurface);

#[derive(Debug)]
pub struct SurfaceTexture(pub(crate) EGLSurfaceTexture);

#[derive(Clone, Debug)]
pub struct NativeWidget {
    pub(crate) size: Size2D<i32>,
    pub(crate) window: *mut c_void,
}

unsafe impl Send for Surface {}

pub struct SurfaceDataGuard<'a> {
    phantom: PhantomData<&'a ()>,
}
