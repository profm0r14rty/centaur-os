//! Time source for log timestamps.
//!
//! Phase 1 only needs a stable, cheap value so the record format can be
//! exercised. The real monotonic clock arrives with the TSC in Phase 2; this
//! stub returns zero microseconds until then.

/// Return microseconds since boot.
///
/// TODO(phase-2): replace with a TSC-based conversion.
pub fn uptime_us() -> u64 {
    0
}
