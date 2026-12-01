#![deny(missing_docs)]
//! Monotonic clock arithmetic for the Chiron kernel.
//!
//! All of this crate is pure integer math over counter values. The kernel reads
//! the TSC or HPET and asks this module to convert deltas into nanoseconds; the
//! conversion is unit- and property-tested on the host, including the
//! 64-bit overflow cases that a naive `ticks * 1_000_000_000` would hit.
//!
//! # Time sources
//!
//! The TSC is the monotonic clock. It is converted with a calibrated frequency
//! and clamped so that [`Monotonic::update`] never returns a value below the
//! previous sample. The HPET is only used to calibrate the TSC and the LAPIC
//! timer; the HPET is not the system clock.

#![no_std]

#[cfg(test)]
extern crate std;

pub mod rtc;

/// Nanoseconds in one second.
pub const NS_PER_SEC: u64 = 1_000_000_000;
/// Femtoseconds in one nanosecond.
pub const FS_PER_NS: u64 = 1_000_000;

/// Convert a counter delta at `hz` hertz into nanoseconds.
///
/// The intermediate product uses 128 bits, so deltas above ~18 seconds at
/// 1 GHz and any sane counter frequency do not overflow. A zero frequency
/// yields zero rather than a division by zero.
pub fn ns_from_ticks(ticks: u64, hz: u64) -> u64 {
    if hz == 0 {
        return 0;
    }
    let nanos = (ticks as u128 * NS_PER_SEC as u128) / hz as u128;
    if nanos > u64::MAX as u128 {
        u64::MAX
    } else {
        nanos as u64
    }
}

/// Convert HPET main-counter ticks into nanoseconds.
///
/// `period_fs` is the HPET counter clock period in femtoseconds, as reported by
/// the general-capabilities register.
pub fn ns_from_hpet_ticks(ticks: u64, period_fs: u32) -> u64 {
    let nanos = (ticks as u128 * period_fs as u128) / FS_PER_NS as u128;
    if nanos > u64::MAX as u128 {
        u64::MAX
    } else {
        nanos as u64
    }
}

/// Whether an HPET general-capabilities period is architecturally plausible.
///
/// ACPI defines the period as 1..=100_000_000 femtoseconds. A disabled or
/// unmapped HPET often reads back all ones, which lands outside that range;
/// treating it as usable would produce a nonsense time base, so the caller
/// falls back to the PIT instead.
pub const fn hpet_period_is_sane(period_fs: u32) -> bool {
    period_fs >= 1 && period_fs <= 100_000_000
}

/// Convert nanoseconds into HPET main-counter ticks.
pub fn hpet_ticks_from_ns(ns: u64, period_fs: u32) -> u64 {
    if period_fs == 0 {
        return 0;
    }
    let ticks = (ns as u128 * FS_PER_NS as u128) / period_fs as u128;
    if ticks > u64::MAX as u128 {
        u64::MAX
    } else {
        ticks as u64
    }
}

/// Compute the periodic reload value for a counter running at `hz` that should
/// fire `rate_hz` times per second.
///
/// Returns `None` when the arguments are zero or the reload does not fit in the
/// 32-bit LAPIC timer register.
pub fn reload_for_rate(hz: u64, rate_hz: u64) -> Option<u32> {
    if hz == 0 || rate_hz == 0 {
        return None;
    }
    let reload = hz / rate_hz;
    if reload == 0 || reload > u32::MAX as u64 {
        None
    } else {
        Some(reload as u32)
    }
}

/// Derive a counter frequency from a tick delta over an elapsed nanosecond
/// interval.
///
/// Returns `None` for a zero interval or a zero tick delta, and saturates to
/// `u64::MAX` rather than overflowing.
pub fn hz_from_calibration(ticks: u64, elapsed_ns: u64) -> Option<u64> {
    if ticks == 0 || elapsed_ns == 0 {
        return None;
    }
    let hz = (ticks as u128 * NS_PER_SEC as u128) / elapsed_ns as u128;
    if hz == 0 {
        return None;
    }
    Some(if hz > u64::MAX as u128 {
        u64::MAX
    } else {
        hz as u64
    })
}

/// A monotonic clock that turns raw counter values into non-decreasing
/// nanoseconds.
///
/// The kernel stores the same state in atomics; this type exists so the
/// monotonicity rule can be tested deterministically on the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Monotonic {
    boot_ticks: u64,
    hz: u64,
    last_ns: u64,
}

impl Monotonic {
    /// Create a clock whose first counter sample maps to zero nanoseconds.
    pub const fn new(boot_ticks: u64, hz: u64) -> Self {
        Self {
            boot_ticks,
            hz,
            last_ns: 0,
        }
    }

    /// Return the configured counter frequency.
    pub const fn hz(&self) -> u64 {
        self.hz
    }

    /// Convert `ticks` to nanoseconds and clamp to the previous result.
    pub fn update(&mut self, ticks: u64) -> u64 {
        let delta = ticks.saturating_sub(self.boot_ticks);
        let ns = ns_from_ticks(delta, self.hz);
        if ns > self.last_ns {
            self.last_ns = ns;
        }
        self.last_ns
    }

    /// Return the most recent value without advancing the clock.
    pub const fn last_ns(&self) -> u64 {
        self.last_ns
    }
}

/// Convert a tick count into a whole number of milliseconds (truncating).
pub fn ns_to_ms(ns: u64) -> u64 {
    ns / 1_000_000
}

/// Convert microseconds to nanoseconds, saturating on overflow.
pub fn us_to_ns(us: u64) -> u64 {
    us.saturating_mul(1_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_second_of_ticks_is_one_billion_nanoseconds() {
        assert_eq!(ns_from_ticks(1_000_000_000, 1_000_000_000), NS_PER_SEC);
        assert_eq!(ns_from_ticks(2_500_000, 1_000_000_000), 2_500_000);
        assert_eq!(ns_from_ticks(1_000, 1_000), NS_PER_SEC);
    }

    #[test]
    fn conversions_reject_zero_frequency() {
        assert_eq!(ns_from_ticks(123, 0), 0);
        assert_eq!(ns_from_hpet_ticks(123, 0), 0);
        assert_eq!(hpet_ticks_from_ns(123, 0), 0);
        assert_eq!(reload_for_rate(0, 1000), None);
        assert_eq!(reload_for_rate(1000, 0), None);
        assert_eq!(hz_from_calibration(0, 10), None);
        assert_eq!(hz_from_calibration(10, 0), None);
    }

    #[test]
    fn large_deltas_do_not_overflow() {
        // u64::MAX ticks at 4 GHz is still representable in u64 nanoseconds.
        assert_eq!(
            ns_from_ticks(u64::MAX, 4_000_000_000),
            (u64::MAX as u128 * NS_PER_SEC as u128 / 4_000_000_000) as u64
        );
        // A 1 Hz counter makes the intermediate result exceed u64, so the
        // conversion must saturate rather than wrap.
        assert_eq!(ns_from_ticks(u64::MAX, 1), u64::MAX);
        assert_eq!(us_to_ns(u64::MAX), u64::MAX);
    }

    #[test]
    fn hpet_period_conversion_round_trips() {
        // 10 ns period (100 MHz) => 100 ticks is 1 us.
        assert_eq!(ns_from_hpet_ticks(100, 10_000_000), 1_000);
        assert_eq!(hpet_ticks_from_ns(1_000, 10_000_000), 100);
        // The QEMU HPET period is 100 ns (10 MHz).
        assert_eq!(ns_from_hpet_ticks(10, 100_000_000), 1_000);
    }

    #[test]
    fn lapic_reload_uses_integer_division() {
        assert_eq!(reload_for_rate(100_000_000, 1000), Some(100_000));
        assert_eq!(reload_for_rate(500, 1000), None); // too slow
        assert_eq!(reload_for_rate(u64::MAX, 1), None); // does not fit
    }

    #[test]
    fn calibration_recovers_the_source_frequency() {
        // 10 ms of a 2.4 GHz counter is 24,000,000 ticks.
        assert_eq!(
            hz_from_calibration(24_000_000, 10_000_000),
            Some(2_400_000_000)
        );
    }

    #[test]
    fn monotonic_clock_never_goes_backwards() {
        let mut clock = Monotonic::new(1_000, 1_000_000_000);
        assert_eq!(clock.update(1_000), 0);
        assert_eq!(clock.update(1_001), 1);
        assert_eq!(clock.update(1_000), 1); // stale sample is clamped
        assert_eq!(clock.update(1_100), 100);
        assert_eq!(clock.last_ns(), 100);
    }

    #[test]
    fn hundred_milliseconds_is_a_hundred_million_nanoseconds() {
        let mut clock = Monotonic::new(0, 1_000_000_000);
        let start = clock.update(0);
        let end = clock.update(100_000_000);
        assert_eq!(end - start, 100_000_000);
        assert_eq!(ns_to_ms(end), 100);
    }

    #[test]
    fn hpet_period_must_be_architectural() {
        assert!(!hpet_period_is_sane(0));
        assert!(hpet_period_is_sane(1));
        assert!(hpet_period_is_sane(10_000_000));
        assert!(hpet_period_is_sane(100_000_000));
        assert!(!hpet_period_is_sane(100_000_001));
        assert!(!hpet_period_is_sane(u32::MAX));
    }
}
