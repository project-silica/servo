//! Symbolication by the dynamic linker.
//!
//! A program cannot read the file it was started from, so what there is to go
//! by is what is in memory: for each address, which program or library it is
//! in and where that was put, and the symbols that one offers to others. An
//! address without a symbol is told as its offset there, which a debugger
//! turns into a line with the file the program was built as.

use super::{BytesOrWideString, ResolveWhat, SymbolName};
use core::ffi::{CStr, c_void};
use core::fmt::{self, Write};
use core::ptr;

pub unsafe fn resolve(what: ResolveWhat<'_>, cb: &mut dyn FnMut(&super::Symbol)) {
    let addr = what.address_or_ip();
    let mut info = libc::Dl_info {
        dli_fname: ptr::null(),
        dli_fbase: ptr::null_mut(),
        dli_sname: ptr::null(),
        dli_saddr: ptr::null_mut(),
    };
    // SAFETY: `info` is a place for the answer, and `addr` is not read.
    if unsafe { libc::dladdr(addr, &mut info) } == 0 {
        return;
    }
    let name = |of: *const libc::c_char| {
        // SAFETY: both names are the dynamic linker's, of a library that is
        // not unloaded while code of it runs.
        (!of.is_null()).then(|| unsafe { CStr::from_ptr(of) }.to_bytes())
    };
    let inner = match name(info.dli_sname) {
        Some(symbol) => Symbol {
            name: Name::Symbol(symbol),
            addr: info.dli_saddr,
        },
        None => Symbol {
            name: Name::Offset(Offset::new(
                name(info.dli_fname).unwrap_or_default(),
                addr as usize - info.dli_fbase as usize,
            )),
            addr: info.dli_fbase,
        },
    };
    cb(&super::Symbol { inner });
}

enum Name<'a> {
    Symbol(&'a [u8]),
    Offset(Offset),
}

/// `library+0x1234`, written without allocating: a backtrace may be of a
/// program that cannot.
struct Offset {
    text: [u8; 96],
    len: usize,
}

impl Offset {
    fn new(path: &[u8], offset: usize) -> Offset {
        let mut name = Offset { text: [0; 96], len: 0 };
        let file = path.rsplit(|&b| b == b'/').next().filter(|f| !f.is_empty());
        for part in file.unwrap_or(b"program").utf8_chunks() {
            // Leaves room for the offset.
            for c in part.valid().chars() {
                if name.len < 64 {
                    let _ = name.write_char(c);
                }
            }
        }
        let _ = write!(name, "+{offset:#x}");
        name
    }
}

impl Write for Offset {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let to = self.text.get_mut(self.len..self.len + s.len()).ok_or(fmt::Error)?;
        to.copy_from_slice(s.as_bytes());
        self.len += s.len();
        Ok(())
    }
}

pub struct Symbol<'a> {
    name: Name<'a>,
    addr: *mut c_void,
}

impl Symbol<'_> {
    pub fn name(&self) -> Option<SymbolName<'_>> {
        Some(SymbolName::new(match &self.name {
            Name::Symbol(name) => name,
            Name::Offset(name) => &name.text[..name.len],
        }))
    }

    pub fn addr(&self) -> Option<*mut c_void> {
        Some(self.addr)
    }

    pub fn filename_raw(&self) -> Option<BytesOrWideString<'_>> {
        None
    }

    #[cfg(feature = "std")]
    pub fn filename(&self) -> Option<&::std::path::Path> {
        None
    }

    pub fn lineno(&self) -> Option<u32> {
        None
    }

    pub fn colno(&self) -> Option<u32> {
        None
    }
}

pub unsafe fn clear_symbol_cache() {}
