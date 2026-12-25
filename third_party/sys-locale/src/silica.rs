use alloc::{string::String, vec, vec::Vec};
use core::convert::TryFrom;

const OPTION: &[u8] = b"locale";

pub(crate) fn get() -> impl Iterator<Item = String> {
    option(OPTION)
        .and_then(|tag| String::from_utf8(tag).ok())
        .filter(|tag| !tag.is_empty())
        .into_iter()
}

fn option(key: &[u8]) -> Option<Vec<u8>> {
    let read = |out: &mut [u8]| {
        let len = unsafe {
            libc::__silica_sys_native_option(key.as_ptr(), key.len(), out.as_mut_ptr(), out.len())
        };
        usize::try_from(len).ok()
    };
    let mut value = vec![0; read(&mut [])?];
    read(&mut value)?;
    Some(value)
}
