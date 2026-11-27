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
