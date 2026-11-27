//! Monotonic time and log timestamps.
//!
//! The clock is the TSC converted to nanoseconds by [`crate::timer`]. Records
//! emitted before the timer is calibrated show a zero timestamp; once
//! `timer::init` completes, every log line carries real uptime.

/// Return nanoseconds since boot, monotonically.
///
/// Returns zero until the TSC clock has been calibrated.
pub fn now_ns() -> u64 {
    crate::timer::now_ns()
}

/// Return microseconds since boot (zero until the TSC clock is ready).
pub fn uptime_us() -> u64 {
    now_ns() / 1_000
}

/// Return the CMOS wall clock, or `None` when no stable sample was read.
///
/// The RTC is read on demand; the monotonic clock above is the time source the
/// scheduler and drivers use.
pub fn wall_clock() -> Option<centaur_time::rtc::WallClock> {
    crate::rtc::wall_clock()
}
