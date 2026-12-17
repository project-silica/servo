use alloc::{string::String, vec, vec::Vec};
use core::convert::TryFrom;

/// The start option that says the user's language, as a BCP 47 tag.
const OPTION: &[u8] = b"locale";

/// The language whoever started the program says its user reads: on the
/// desktop, the one chosen in Settings.
pub(crate) fn get() -> impl Iterator<Item = String> {
    option(OPTION)
        .and_then(|tag| String::from_utf8(tag).ok())
        .filter(|tag| !tag.is_empty())
        .into_iter()
}

fn option(key: &[u8]) -> Option<Vec<u8>> {
    let read = |out: &mut [u8]| {
        // SAFETY: `key` and `out` are as long as is said.
        let len = unsafe {
            libc::__silica_sys_native_option(key.as_ptr(), key.len(), out.as_mut_ptr(), out.len())
        };
        usize::try_from(len).ok()
    };
    let mut value = vec![0; read(&mut [])?];
    read(&mut value)?;
    Some(value)
}
