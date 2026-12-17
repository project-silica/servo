//! Maps on Silica.
//!
//! A file's map is memory of the program's own that holds the file's bytes
//! as they were when it was made: what is written to the file later does not
//! show in it, and what is written to it stays in the program. A map whose
//! changes would reach the file does not exist, and [`MmapInner::map_mut`]
//! says so.

use std::fs::File;
use std::io;
use std::mem::ManuallyDrop;
use std::os::fd::{FromRawFd, RawFd};

const PAGE: usize = 4096;

pub struct MmapInner {
    /// The first byte asked for, in the map's first page.
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the memory is this map's alone, and is reached through it as the
// borrow of it allows.
unsafe impl Send for MmapInner {}
// SAFETY: as above.
unsafe impl Sync for MmapInner {}

fn done(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl MmapInner {
    fn new(
        len: usize,
        prot: libc::c_int,
        flags: libc::c_int,
        file: RawFd,
        offset: u64,
    ) -> io::Result<MmapInner> {
        let skip = (offset % PAGE as u64) as usize;
        let start = libc::off_t::try_from(offset - skip as u64)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // A map of nothing still has a place: one page.
        // SAFETY: the system chooses where, so nothing already mapped changes.
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), (len + skip).max(1), prot, flags, file, start) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `skip` is inside the first page of the map.
        let ptr = unsafe { ptr.cast::<u8>().add(skip) };
        Ok(MmapInner { ptr, len })
    }

    /// The whole map: its first page and its length from there.
    fn whole(&self) -> (*mut libc::c_void, usize) {
        let skip = self.ptr as usize % PAGE;
        // SAFETY: the map starts at the page that holds `ptr`.
        (unsafe { self.ptr.sub(skip) }.cast(), (self.len + skip).max(1))
    }

    pub fn map(len: usize, file: RawFd, offset: u64, _: bool, _: bool, _: bool) -> io::Result<MmapInner> {
        MmapInner::new(len, libc::PROT_READ, libc::MAP_PRIVATE, file, offset)
    }

    pub fn map_exec(len: usize, file: RawFd, offset: u64, _: bool, _: bool, _: bool) -> io::Result<MmapInner> {
        MmapInner::new(len, libc::PROT_READ | libc::PROT_EXEC, libc::MAP_PRIVATE, file, offset)
    }

    pub fn map_mut(_: usize, _: RawFd, _: u64, _: bool, _: bool, _: bool) -> io::Result<MmapInner> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn map_copy(len: usize, file: RawFd, offset: u64, _: bool, _: bool, _: bool) -> io::Result<MmapInner> {
        MmapInner::new(len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE, file, offset)
    }

    pub fn map_copy_read_only(
        len: usize,
        file: RawFd,
        offset: u64,
        _: bool,
        _: bool,
        _: bool,
    ) -> io::Result<MmapInner> {
        MmapInner::new(len, libc::PROT_READ, libc::MAP_PRIVATE, file, offset)
    }

    /// Memory alone. It has large pages wherever it is large enough for
    /// them, and is all there from the start.
    pub fn map_anon(len: usize, _stack: bool, _populate: bool, _huge: Option<u8>, _: bool) -> io::Result<MmapInner> {
        MmapInner::new(len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANON, -1, 0)
    }

    /// No map has changes that would go to a file.
    pub fn flush(&self, offset: usize, len: usize) -> io::Result<()> {
        if offset > self.len || len > self.len - offset {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(())
    }

    pub fn flush_async(&self, offset: usize, len: usize) -> io::Result<()> {
        self.flush(offset, len)
    }

    fn protect(&mut self, prot: libc::c_int) -> io::Result<()> {
        let (ptr, len) = self.whole();
        // SAFETY: the whole of this map and nothing else, borrowed here alone.
        done(unsafe { libc::mprotect(ptr, len, prot) })
    }

    pub fn make_read_only(&mut self) -> io::Result<()> {
        self.protect(libc::PROT_READ)
    }

    pub fn make_exec(&mut self) -> io::Result<()> {
        self.protect(libc::PROT_READ | libc::PROT_EXEC)
    }

    pub fn make_mut(&mut self) -> io::Result<()> {
        self.protect(libc::PROT_READ | libc::PROT_WRITE)
    }

    #[inline]
    pub fn ptr(&self) -> *const u8 {
        self.ptr
    }

    #[inline]
    pub fn mut_ptr(&mut self) -> *mut u8 {
        self.ptr
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Every file is safe to map: no one else can change the map's bytes.
    #[allow(clippy::unnecessary_wraps)]
    pub fn check_safe_to_map(_: RawFd, _: u64, _: usize) -> Result<(), crate::MapIfSafeError> {
        Ok(())
    }
}

impl Drop for MmapInner {
    fn drop(&mut self) {
        let (ptr, len) = self.whole();
        // SAFETY: the whole of this map, which nothing borrows any more.
        unsafe { libc::munmap(ptr, len) };
    }
}

pub fn file_len(file: RawFd) -> io::Result<u64> {
    // SAFETY: the caller's descriptor, open, and left open.
    let file = ManuallyDrop::new(unsafe { File::from_raw_fd(file) });
    Ok(file.metadata()?.len())
}
