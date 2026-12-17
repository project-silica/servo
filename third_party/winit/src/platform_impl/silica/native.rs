//! `silica_window_t` (`silica_window.h`): what a graphics driver needs of a window.
//!
//! This is the one place where the backend meets C. The table lives in the
//! window's [`Shared`] allocation and is handed out as its raw window handle;
//! every entry goes straight to a safe method of [`Shared`].

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};

use silica_sdk::native::CapHandle;

use super::window::{Image, Memory, Presented, Rect, Shared};

const VERSION: u32 = 2;

const OK: i32 = 0;
const RESIZED: i32 = 1;
const GONE: i32 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
struct Size {
    width: u32,
    height: u32,
    top: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawImage {
    size: Size,
    stride: u32,
    format: u32,
    buffer: u64,
    kind: u32,
    pixels: *mut c_void,
}

/// `silica_window_memory_t`.
const GPU_BUFFER: u32 = 1;

/// `silica_window_t`.
#[repr(C)]
pub(super) struct NativeWindow {
    version: u32,
    data: *const c_void,
    size: unsafe extern "C" fn(*mut c_void, *mut Size) -> i32,
    set_images: unsafe extern "C" fn(*mut c_void, *const RawImage, u32) -> u64,
    release_images: unsafe extern "C" fn(*mut c_void, u64),
    present: unsafe extern "C" fn(*mut c_void, u64, u32, *const Rect, u32) -> i32,
}

// SAFETY: the table is immutable, and `data` names the `Shared` that holds it,
// whose methods lock.
unsafe impl Send for NativeWindow {}
// SAFETY: as above.
unsafe impl Sync for NativeWindow {}

impl NativeWindow {
    /// The table for the `Shared` at `data`, which holds it.
    pub(super) fn new(data: *const Shared) -> Self {
        Self { version: VERSION, data: data.cast(), size, set_images, release_images, present }
    }
}

/// Run `f` on the window behind `data`. A panic must not cross into C: the
/// window counts as gone.
///
/// # Safety
/// `data` is the `data` of a [`NativeWindow`] whose window is alive: a driver
/// destroys its surface before the window (`EGLNativeWindowType` contract).
unsafe fn with<R>(data: *mut c_void, gone: R, f: impl FnOnce(&Shared) -> R) -> R {
    // SAFETY: the caller's contract; `Shared` is only ever borrowed shared.
    let shared = unsafe { &*data.cast::<Shared>() };
    catch_unwind(AssertUnwindSafe(|| f(shared))).unwrap_or(gone)
}

unsafe extern "C" fn size(data: *mut c_void, out: *mut Size) -> i32 {
    // SAFETY: the driver passes back `data` and a `Size` to fill.
    unsafe {
        with(data, GONE, |w| {
            let (width, height, top) = w.frame_size();
            out.write(Size { width, height, top });
            OK
        })
    }
}

unsafe extern "C" fn set_images(data: *mut c_void, images: *const RawImage, count: u32) -> u64 {
    // SAFETY: the driver passes back `data` and `count` images it filled in.
    unsafe {
        let raw = std::slice::from_raw_parts(images, count as usize);
        with(data, 0, |w| {
            w.set_images(
                raw.iter()
                    .map(|i| {
                        let words = i.stride as usize / 4 * (i.size.top + i.size.height) as usize;
                        Image::new(
                            (i.size.width, i.size.height, i.size.top),
                            i.stride,
                            match i.kind {
                                GPU_BUFFER => Memory::Gpu { format: i.format },
                                _ => Memory::Frame,
                            },
                            CapHandle::from_raw(i.buffer),
                            // SAFETY: the driver keeps this memory mapped until
                            // `release_images`, and does not write the rows above
                            // the picture; it is done drawing at `present`.
                            std::slice::from_raw_parts_mut(i.pixels.cast(), words),
                        )
                    })
                    .collect(),
            )
        })
    }
}

unsafe extern "C" fn release_images(data: *mut c_void, images: u64) {
    // SAFETY: the driver passes back `data`.
    unsafe { with(data, (), |w| w.release_images(images)) }
}

unsafe extern "C" fn present(
    data: *mut c_void,
    images: u64,
    index: u32,
    damage: *const Rect,
    damage_count: u32,
) -> i32 {
    // SAFETY: the driver passes back `data` and `damage_count` rectangles
    // (which may be none, with a null pointer).
    unsafe {
        let damage: &[Rect] = if damage_count == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(damage, damage_count as usize)
        };
        with(data, GONE, |w| match w.present(images, index, damage) {
            Presented::Shown => OK,
            Presented::Resized => RESIZED,
            Presented::Gone => GONE,
        })
    }
}
