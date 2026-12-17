//! OpenGL ES 3.x rendering contexts on Silica.

use crate::base::egl::context::EGLBackedContext;
pub use crate::base::egl::context::{ContextDescriptor, NativeContext};
use crate::Gl;

/// Represents an OpenGL ES rendering context on Silica.
pub struct Context(pub(crate) EGLBackedContext, pub(crate) Gl);
