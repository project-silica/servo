//! Native Silica OS EGL/GLES 3.2 backend over Mesa Zink/Venus (`libEGL.so.1` + `libGLESv2.so.2`).

pub mod connection;
pub mod context;
pub mod device;
pub mod surface;

crate::implement_interfaces!();
