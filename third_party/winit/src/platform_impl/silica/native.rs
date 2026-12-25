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

const GPU_BUFFER: u32 = 1;

#[repr(C)]
pub(super) struct NativeWindow {
    version: u32,
    data: *const c_void,
    size: unsafe extern "C" fn(*mut c_void, *mut Size) -> i32,
    set_images: unsafe extern "C" fn(*mut c_void, *const RawImage, u32) -> u64,
    release_images: unsafe extern "C" fn(*mut c_void, u64),
    present: unsafe extern "C" fn(*mut c_void, u64, u32, *const Rect, u32) -> i32,
}

unsafe impl Send for NativeWindow {}
unsafe impl Sync for NativeWindow {}

impl NativeWindow {
    pub(super) fn new(data: *const Shared) -> Self {
        Self { version: VERSION, data: data.cast(), size, set_images, release_images, present }
    }
}

unsafe fn with<R>(data: *mut c_void, gone: R, f: impl FnOnce(&Shared) -> R) -> R {
    let shared = unsafe { &*data.cast::<Shared>() };
    catch_unwind(AssertUnwindSafe(|| f(shared))).unwrap_or(gone)
}

unsafe extern "C" fn size(data: *mut c_void, out: *mut Size) -> i32 {
    unsafe {
        with(data, GONE, |w| {
            let (width, height, top) = w.frame_size();
            out.write(Size { width, height, top });
            OK
        })
    }
}

unsafe extern "C" fn set_images(data: *mut c_void, images: *const RawImage, count: u32) -> u64 {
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
                            std::slice::from_raw_parts_mut(i.pixels.cast(), words),
                        )
                    })
                    .collect(),
            )
        })
    }
}

unsafe extern "C" fn release_images(data: *mut c_void, images: u64) {
    unsafe { with(data, (), |w| w.release_images(images)) }
}

unsafe extern "C" fn present(
    data: *mut c_void,
    images: u64,
    index: u32,
    damage: *const Rect,
    damage_count: u32,
) -> i32 {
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
