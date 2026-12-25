// Copyright 2016 Amanieu d'Antras
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

use core::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const PARKED: i32 = 1;
const UNPARKED: i32 = 0;

pub struct ThreadParker {
    futex: AtomicI32,
}

impl super::ThreadParkerT for ThreadParker {
    type UnparkHandle = UnparkHandle;

    const IS_CHEAP_TO_CONSTRUCT: bool = true;

    #[inline]
    fn new() -> ThreadParker {
        ThreadParker {
            futex: AtomicI32::new(UNPARKED),
        }
    }

    #[inline]
    unsafe fn prepare_park(&self) {
        self.futex.store(PARKED, Ordering::Relaxed);
    }

    #[inline]
    unsafe fn timed_out(&self) -> bool {
        self.futex.load(Ordering::Relaxed) != UNPARKED
    }

    #[inline]
    unsafe fn park(&self) {
        while self.futex.load(Ordering::Acquire) != UNPARKED {
            self.futex_wait(None);
        }
    }

    #[inline]
    unsafe fn park_until(&self, timeout: Instant) -> bool {
        while self.futex.load(Ordering::Acquire) != UNPARKED {
            let now = Instant::now();
            if timeout <= now {
                return false;
            }
            self.futex_wait(Some(timeout - now));
        }
        true
    }

    #[inline]
    unsafe fn unpark_lock(&self) -> UnparkHandle {
        self.futex.store(UNPARKED, Ordering::Release);

        UnparkHandle { futex: self.futex.as_ptr() }
    }
}

impl ThreadParker {
    #[inline]
    fn futex_wait(&self, timeout: Option<Duration>) {
        let timeout = timeout.and_then(|t| Some((i64::try_from(t.as_secs()).ok()?, t.subsec_nanos())));
        let (secs, nanos) = timeout.unwrap_or_default();
        let r = unsafe {
            libc::__silica_sys_futex_wait(
                self.futex.as_ptr(),
                PARKED,
                timeout.is_some() as i32,
                secs,
                nanos as i64,
            )
        };
        debug_assert!(r == 0 || r == libc::EAGAIN || (timeout.is_some() && r == libc::ETIMEDOUT));
    }
}

pub struct UnparkHandle {
    futex: *const i32,
}

impl super::UnparkHandleT for UnparkHandle {
    #[inline]
    unsafe fn unpark(self) {
        let r = libc::__silica_sys_futex_wake(self.futex, 0);
        debug_assert_eq!(r, 0);
    }
}

#[inline]
pub fn thread_yield() {
    thread::yield_now();
}
