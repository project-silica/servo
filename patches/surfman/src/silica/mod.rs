//! Minimal Silica platform backend for `surfman`.
//!
//! On Silica, Servo renders natively through `SilicaRenderingContext` backed directly by
//! Mozilla `swgl` and `silica.ui.Surface`. This module supplies the `surfman::default`
//! types so Servo's shared paint types compile cleanly without X11/Wayland/EGL.

#![allow(missing_docs)]

pub mod connection {
    use super::device::{Adapter, Device};
    use super::surface::NativeWidget;
    use crate::{Error, GLApi};
    use euclid::default::Size2D;
    use std::os::raw::c_void;

    #[derive(Clone)]
    pub struct Connection;

    impl Connection {
        pub fn new() -> Result<Self, Error> {
            Ok(Self)
        }
        pub fn gl_api(&self) -> GLApi {
            GLApi::GL
        }
        pub fn create_adapter(&self) -> Result<Adapter, Error> {
            Ok(Adapter)
        }
        pub fn create_hardware_adapter(&self) -> Result<Adapter, Error> {
            Err(Error::NoAdapterFound)
        }
        pub fn create_low_power_adapter(&self) -> Result<Adapter, Error> {
            Ok(Adapter)
        }
        pub fn create_software_adapter(&self) -> Result<Adapter, Error> {
            Ok(Adapter)
        }
        pub fn create_device(&self, _adapter: &Adapter) -> Result<Device, Error> {
            Ok(Device)
        }
        pub fn from_display_handle(_handle: raw_window_handle::DisplayHandle) -> Result<Self, Error> {
            Ok(Self)
        }
        pub unsafe fn create_native_widget_from_ptr(&self, _raw: *mut c_void, size: Size2D<i32>) -> NativeWidget {
            NativeWidget { size }
        }
        pub fn create_native_widget_from_window_handle(
            &self,
            _window: raw_window_handle::WindowHandle,
            size: Size2D<i32>,
        ) -> Result<NativeWidget, Error> {
            Ok(NativeWidget { size })
        }
    }
}

pub mod context {
    use crate::ContextAttributes;

    #[derive(Clone)]
    pub struct ContextDescriptor {
        pub(crate) attributes: ContextAttributes,
    }

    pub struct Context {
        pub(crate) id: crate::ContextID,
        pub(crate) descriptor: ContextDescriptor,
    }
}

pub mod surface {
    use euclid::default::Size2D;
    use glow::Texture;

    #[derive(Clone, Copy, Debug)]
    pub struct NativeWidget {
        pub size: Size2D<i32>,
    }

    #[derive(Debug)]
    pub struct Surface {
        pub(crate) size: Size2D<i32>,
        pub(crate) id: crate::SurfaceID,
        pub(crate) context_id: crate::ContextID,
    }

    #[derive(Debug)]
    pub struct SurfaceTexture {
        pub(crate) surface: Surface,
        pub(crate) texture: Option<Texture>,
    }
}

pub mod device {
    use super::connection::Connection;
    use super::context::{Context, ContextDescriptor};
    use super::surface::{NativeWidget, Surface, SurfaceTexture};
    use crate::{ContextAttributes, ContextID, Error, GLApi, SurfaceAccess, SurfaceID, SurfaceInfo, SurfaceType};
    use euclid::default::Size2D;
    use glow::Texture;
    use std::os::raw::c_void;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    #[derive(Clone)]
    pub struct Adapter;

    pub struct Device;

    impl Device {
        pub fn connection(&self) -> Connection {
            Connection
        }
        pub fn adapter(&self) -> Adapter {
            Adapter
        }
        pub fn gl_api(&self) -> GLApi {
            GLApi::GL
        }
        pub fn create_context_descriptor(&self, attributes: &ContextAttributes) -> Result<ContextDescriptor, Error> {
            Ok(ContextDescriptor { attributes: *attributes })
        }
        pub fn create_context(
            &self,
            descriptor: &ContextDescriptor,
            _share_with: Option<&Context>,
        ) -> Result<Context, Error> {
            Ok(Context {
                id: ContextID(NEXT_ID.fetch_add(1, Ordering::Relaxed)),
                descriptor: descriptor.clone(),
            })
        }
        pub fn destroy_context(&self, _context: &mut Context) -> Result<(), Error> {
            Ok(())
        }
        pub fn context_descriptor(&self, context: &Context) -> ContextDescriptor {
            context.descriptor.clone()
        }
        pub fn make_context_current(&self, _context: &Context) -> Result<(), Error> {
            Ok(())
        }
        pub fn make_no_context_current(&self) -> Result<(), Error> {
            Ok(())
        }
        pub fn context_descriptor_attributes(&self, descriptor: &ContextDescriptor) -> ContextAttributes {
            descriptor.attributes
        }
        pub fn get_proc_address(&self, _context: &Context, _symbol_name: &str) -> *const c_void {
            core::ptr::null()
        }
        pub fn bind_surface_to_context(&self, _context: &mut Context, _surface: Surface) -> Result<(), (Error, Surface)> {
            Err((Error::Unimplemented, _surface))
        }
        pub fn unbind_surface_from_context(&self, _context: &mut Context) -> Result<Option<Surface>, Error> {
            Ok(None)
        }
        pub fn context_id(&self, context: &Context) -> ContextID {
            context.id
        }
        pub fn context_surface_info(&self, _context: &Context) -> Result<Option<SurfaceInfo>, Error> {
            Ok(None)
        }
        pub fn create_surface(
            &self,
            context: &Context,
            _surface_access: SurfaceAccess,
            surface_type: SurfaceType<NativeWidget>,
        ) -> Result<Surface, Error> {
            let size = match surface_type {
                SurfaceType::Generic { size } => size,
                SurfaceType::Widget { native_widget } => native_widget.size,
            };
            Ok(Surface {
                size,
                id: SurfaceID(NEXT_ID.fetch_add(1, Ordering::Relaxed) as usize),
                context_id: context.id,
            })
        }
        pub fn create_surface_texture(
            &self,
            _context: &mut Context,
            surface: Surface,
        ) -> Result<SurfaceTexture, (Error, Surface)> {
            Ok(SurfaceTexture { surface, texture: None })
        }
        pub fn destroy_surface(&self, _context: &mut Context, _surface: &mut Surface) -> Result<(), Error> {
            Ok(())
        }
        pub fn destroy_surface_texture(
            &self,
            _context: &mut Context,
            surface_texture: SurfaceTexture,
        ) -> Result<Surface, (Error, SurfaceTexture)> {
            Ok(surface_texture.surface)
        }
        pub fn surface_gl_texture_target(&self) -> u32 {
            glow::TEXTURE_2D
        }
        pub fn present_bound_surface(&self, _context: &mut Context) -> Result<(), Error> {
            Ok(())
        }
        pub fn present_surface(&self, _context: &Context, _surface: &mut Surface) -> Result<(), Error> {
            Ok(())
        }
        pub fn resize_bound_surface(&self, _context: &mut Context, _size: Size2D<i32>) -> Result<(), Error> {
            Ok(())
        }
        pub fn resize_surface(&self, _context: &Context, surface: &mut Surface, size: Size2D<i32>) -> Result<(), Error> {
            surface.size = size;
            Ok(())
        }
        pub fn surface_info(&self, surface: &Surface) -> SurfaceInfo {
            SurfaceInfo {
                size: surface.size,
                id: surface.id,
                context_id: surface.context_id,
                framebuffer_object: None,
            }
        }
        pub fn surface_texture_object(&self, surface_texture: &SurfaceTexture) -> Option<Texture> {
            surface_texture.texture
        }
    }
}

crate::implement_interfaces!();
