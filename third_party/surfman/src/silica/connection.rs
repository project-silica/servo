//! Represents a connection to Silica's EGL display.

use super::device::{Adapter, Device, NativeDevice};
use super::surface::NativeWidget;
use crate::base::egl::device::EGL_FUNCTIONS;
use crate::egl;
use crate::egl::types::EGLDisplay;
use crate::info::GLApi;
use crate::Error;

use euclid::default::Size2D;
use raw_window_handle::RawWindowHandle;

use std::os::raw::c_void;
use std::sync::Arc;

/// A connection to Silica's GPU EGL display.
#[derive(Clone)]
pub struct Connection {
    pub(crate) native_connection: Arc<NativeConnectionWrapper>,
}

/// Native connections.
#[derive(Clone)]
pub struct NativeConnection(Arc<NativeConnectionWrapper>);

/// Native connection wrapper holding the initialized `EGLDisplay`.
pub struct NativeConnectionWrapper {
    pub(crate) egl_display: EGLDisplay,
}

unsafe impl Send for NativeConnectionWrapper {}
unsafe impl Sync for NativeConnectionWrapper {}

impl Connection {
    /// Opens Silica's EGL display.
    #[inline]
    pub fn new() -> Result<Connection, Error> {
        unsafe {
            EGL_FUNCTIONS.with(|egl| {
                let egl_display = egl.GetDisplay(egl::DEFAULT_DISPLAY);
                if egl_display == egl::NO_DISPLAY {
                    return Err(Error::ConnectionFailed);
                }

                let (mut egl_major_version, mut egl_minor_version) = (0, 0);
                let ok =
                    egl.Initialize(egl_display, &mut egl_major_version, &mut egl_minor_version);
                if ok == egl::FALSE {
                    return Err(Error::ConnectionFailed);
                }

                let native_connection =
                    NativeConnection(Arc::new(NativeConnectionWrapper { egl_display }));

                Connection::from_native_connection(native_connection)
            })
        }
    }

    /// Wraps an existing native connection.
    #[inline]
    pub unsafe fn from_native_connection(
        native_connection: NativeConnection,
    ) -> Result<Connection, Error> {
        Ok(Connection {
            native_connection: native_connection.0,
        })
    }

    /// Returns the underlying native connection.
    #[inline]
    pub fn native_connection(&self) -> NativeConnection {
        NativeConnection(self.native_connection.clone())
    }

    /// Returns the OpenGL API flavor supported on Silica (OpenGL ES 3.x).
    #[inline]
    pub fn gl_api(&self) -> GLApi {
        GLApi::GLES
    }

    /// Returns the default hardware adapter.
    #[inline]
    pub fn create_adapter(&self) -> Result<Adapter, Error> {
        self.create_hardware_adapter()
    }

    /// Returns the hardware GPU adapter (Venus Vulkan -> Zink GLES 3.2).
    #[inline]
    pub fn create_hardware_adapter(&self) -> Result<Adapter, Error> {
        Ok(Adapter::hardware())
    }

    /// Returns the low-power GPU adapter.
    #[inline]
    pub fn create_low_power_adapter(&self) -> Result<Adapter, Error> {
        Ok(Adapter::low_power())
    }

    /// Returns the software adapter.
    #[inline]
    pub fn create_software_adapter(&self) -> Result<Adapter, Error> {
        Ok(Adapter::software())
    }

    /// Opens the thread-local device for the given adapter.
    #[inline]
    pub fn create_device(&self, adapter: &Adapter) -> Result<Device, Error> {
        Device::new(self, adapter)
    }

    /// Opens a device from a native device handle.
    #[inline]
    pub unsafe fn create_device_from_native_device(
        &self,
        native_device: NativeDevice,
    ) -> Result<Device, Error> {
        Device::new(self, &native_device.adapter)
    }

    /// Opens a display connection from a `DisplayHandle`.
    pub fn from_display_handle(_: raw_window_handle::DisplayHandle) -> Result<Connection, Error> {
        Connection::new()
    }

    /// Creates a native widget from a `silica_window_t` pointer.
    pub unsafe fn create_native_widget_from_ptr(
        &self,
        raw: *mut c_void,
        size: Size2D<i32>,
    ) -> NativeWidget {
        NativeWidget { size, window: raw }
    }

    /// Creates a native widget from a `WindowHandle`.
    #[inline]
    pub fn create_native_widget_from_window_handle(
        &self,
        handle: raw_window_handle::WindowHandle,
        size: Size2D<i32>,
    ) -> Result<NativeWidget, Error> {
        match handle.as_raw() {
            RawWindowHandle::Silica(handle) => Ok(NativeWidget {
                size,
                window: handle.window.as_ptr(),
            }),
            _ => Err(Error::IncompatibleNativeWidget),
        }
    }
}
