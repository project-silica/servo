/// Silica's monotonic clock, which counts from the machine's start and does
/// not stop: the machine is on or off, and has no sleep between.
fn monotonic() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a place for the answer. There is always this clock.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

pub fn now_including_suspend() -> u64 {
    monotonic()
}

pub fn now_awake() -> u64 {
    monotonic()
}
