use crate::base::egl::context::EGLBackedContext;
pub use crate::base::egl::context::{ContextDescriptor, NativeContext};
use crate::Gl;

pub struct Context(pub(crate) EGLBackedContext, pub(crate) Gl);
