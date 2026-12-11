use crate::Error;
use core::mem::MaybeUninit;

unsafe extern "C" {
    fn __silica_sys_getentropy(buf: *mut u8, len: usize) -> i32;
}

pub use crate::util::{inner_u32, inner_u64};

#[inline]
pub fn fill_inner(dest: &mut [MaybeUninit<u8>]) -> Result<(), Error> {
    if dest.is_empty() {
        return Ok(());
    }
    let rc = unsafe { __silica_sys_getentropy(dest.as_mut_ptr() as *mut u8, dest.len()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(Error::from_errno(rc))
    }
}
