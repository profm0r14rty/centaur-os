//! Time sources and periodic timer.
//!
//! The TSC is the monotonic system clock. Its frequency comes from
//! `CPUID.0x15`, a calibration loop against the HPET, or (last resort)
//! `CPUID.0x16`. The LAPIC timer is calibrated in the same window and then runs
//! periodically at [`DEFAULT_TICK_HZ`]. The HPET is only a calibration
//! reference; the PIT channel 2 is the fallback when no HPET exists.
//!
//! `now_ns` clamps to the previous value so the clock is non-decreasing even if
//! two reads observe the TSC out of order on a future SMP system.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use centaur_cpu::{select_tsc_frequency, TscFrequency};
use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_mm::PAGE_SIZE;
use centaur_time::{
    hpet_period_is_sane, hz_from_calibration, ns_from_hpet_ticks, ns_from_ticks, reload_for_rate,
    NS_PER_SEC,
};

use crate::acpi::AcpiInfo;
use crate::apic;
use crate::cpu;
use crate::mmio::{self, CacheType, IoMapping};

/// Interrupt vector used by the periodic LAPIC timer.
pub const TIMER_VECTOR: u8 = 0x40;
/// Default tick rate.
pub const DEFAULT_TICK_HZ: u32 = 1000;
/// Calibration interval in nanoseconds.
const CALIBRATION_NS: u64 = 10_000_000;
/// Interval proven by the gate.
///
/// The sample window is deliberately longer than a scheduling quantum: a
/// hypervisor can deschedule a vCPU for tens of milliseconds, coalescing
/// periodic LAPIC interrupts and making a 100 ms sample look like a slow
/// timer. A 500 ms window averages over that jitter; the accepted ratio is
/// unchanged.
#[cfg(feature = "selftest")]
pub const SELF_TEST_NS: u64 = 500_000_000;
/// Minimum number of ticks expected in [`SELF_TEST_NS`] (50%, covering TCG
/// jitter and a single host-scheduler preemption).
#[cfg(feature = "selftest")]
const SELF_TEST_MIN_TICKS: u64 = 250;

/// HPET register offsets.
const HPET_GCAP: u64 = 0x00;
const HPET_GCONF: u64 = 0x10;
const HPET_MAIN_COUNTER: u64 = 0xF0;
/// HPET general-config enable bit.
const HPET_ENABLE: u64 = 1;

/// MSR that arms the per-CPU TSC-deadline timer.
const IA32_TSC_DEADLINE: u32 = 0x6E0;

/// PIT input frequency.
const PIT_HZ: u64 = 1_193_182;
/// PIT channel 2 count for a 10 ms delay.
const PIT_10MS_COUNT: u16 = (PIT_HZ * CALIBRATION_NS / NS_PER_SEC) as u16;

/// TSC frequency in hertz.
static TSC_HZ: AtomicU64 = AtomicU64::new(0);
/// TSC value captured when the clock was initialised.
static BOOT_TSC: AtomicU64 = AtomicU64::new(0);
/// Last value returned by [`now_ns`], for monotonic clamping.
static LAST_NS: AtomicU64 = AtomicU64::new(0);
/// Number of periodic ticks delivered.
static TICKS: AtomicU64 = AtomicU64::new(0);
/// Configured tick rate.
static TICK_HZ: AtomicU32 = AtomicU32::new(DEFAULT_TICK_HZ);
/// Whether the TSC clock is ready.
static READY: AtomicBool = AtomicBool::new(false);
/// Virtual base of the HPET main counter, or zero.
static HPET_BASE: AtomicU64 = AtomicU64::new(0);
/// Owns the HPET mapping while the counter is used.
static HPET_MAPPING: IrqSpinLock<Option<IoMapping>> = IrqSpinLock::new(None);
/// HPET counter period in femtoseconds.
static HPET_PERIOD_FS: AtomicU32 = AtomicU32::new(0);
/// Calibrated LAPIC timer frequency.
static LAPIC_HZ: AtomicU64 = AtomicU64::new(0);
/// Timer hardware selected for the boot CPU.
static TIMER_MODE: AtomicBool = AtomicBool::new(false);
/// TSC cycles between periodic ticks when [`TIMER_MODE`] is TSC-deadline.
static TICK_TSC_CYCLES: AtomicU64 = AtomicU64::new(0);

/// Bring up the HPET reference, the TSC clock, and the periodic LAPIC timer.
///
/// Returns `false` when no calibration reference or LAPIC timer is available.
pub fn init(acpi: &AcpiInfo) -> bool {
    crate::bootstep!(12, "hpet-before");
    let hpet = setup_hpet(acpi);
    crate::bootstep!(13, "hpet-after");

    // One calibration window supplies both the LAPIC and (when CPUID cannot)
    // the TSC frequency.
    crate::bootstep!(14, "lapic-calibration-before");
    let Some(calibration) = calibrate(hpet) else {
        warn!(target: "time", "timer calibration failed");
        return false;
    };
    crate::bootstep!(15, "lapic-calibration-after");

    crate::bootstep!(16, "tsc-calibration-before");
    let tsc = detect_tsc_frequency(calibration);
    crate::bootstep!(17, "tsc-calibration-after");
    let Some(tsc) = tsc else {
        warn!(target: "time", "cannot determine the TSC frequency");
        return false;
    };

    let lapic_hz = LAPIC_HZ.load(Ordering::Acquire);
    if lapic_hz == 0 {
        warn!(target: "time", "cannot determine the LAPIC timer frequency");
        return false;
    }

    TSC_HZ.store(tsc.hz, Ordering::Release);
    BOOT_TSC.store(cpu::rdtsc(), Ordering::Release);
    LAST_NS.store(0, Ordering::Release);
    READY.store(true, Ordering::Release);

    if !set_tick_hz(DEFAULT_TICK_HZ) {
        warn!(target: "time", "cannot program the periodic timer");
        READY.store(false, Ordering::Release);
        return false;
    }

    let invariant = crate::features::features().invariant_tsc;
    info!(
        target: "time",
        "TSC {} Hz ({}), invariant={}, LAPIC {} Hz, tick {} Hz, HPET {}, mode {}",
        tsc.hz,
        tsc.source.as_str(),
        invariant,
        lapic_hz,
        TICK_HZ.load(Ordering::Acquire),
        if hpet { "enabled" } else { "unavailable" },
        if TIMER_MODE.load(Ordering::Acquire) {
            "tsc-deadline"
        } else {
            "lapic-periodic"
        },
    );
    crate::kqtest!("QTEST: hpet {}", if hpet { "present" } else { "absent" });
    crate::kqtest!(
        "QTEST: tsc {}",
        if invariant {
            "invariant"
        } else {
            "not invariant"
        }
    );
    crate::kqtest!(
        "QTEST: timer {}",
        if TIMER_MODE.load(Ordering::Acquire) {
            "deadline"
        } else {
            "periodic"
        }
    );
    true
}

/// Set the periodic tick rate and restart the LAPIC timer.
///
/// Returns `false` for zero or unrepresentable rates.
pub fn set_tick_hz(hz: u32) -> bool {
    if hz == 0 {
        return false;
    }
    if crate::features::features().tsc_deadline {
        let tsc_hz = TSC_HZ.load(Ordering::Acquire);
        if tsc_hz == 0 {
            return false;
        }
        let cycles = tsc_hz / u64::from(hz);
        if cycles == 0 {
            return false;
        }
        TICK_HZ.store(hz, Ordering::Release);
        TICK_TSC_CYCLES.store(cycles, Ordering::Release);
        TIMER_MODE.store(true, Ordering::Release);
        apic::timer_start_deadline();
        arm_tsc_deadline();
        return true;
    }

    let lapic_hz = LAPIC_HZ.load(Ordering::Acquire);
    let Some(reload) = reload_for_rate(lapic_hz, u64::from(hz)) else {
        return false;
    };
    TICK_HZ.store(hz, Ordering::Release);
    TIMER_MODE.store(false, Ordering::Release);
    apic::timer_start_periodic(reload);
    true
}

/// Arm the boot CPU's TSC-deadline timer for the next tick.
fn arm_tsc_deadline() {
    let cycles = TICK_TSC_CYCLES.load(Ordering::Acquire);
    if cycles == 0 {
        return;
    }
    cpu::wrmsr(IA32_TSC_DEADLINE, cpu::rdtsc().saturating_add(cycles));
}

/// The reload value an application processor should use for its own periodic
/// LAPIC timer, or `None` before calibration.
pub fn ap_reload() -> Option<u32> {
    let lapic_hz = LAPIC_HZ.load(Ordering::Acquire);
    let hz = TICK_HZ.load(Ordering::Acquire);
    reload_for_rate(lapic_hz, u64::from(hz))
}

/// Increment the tick counter. Called from the trap dispatcher on the BSP.
pub fn on_tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
    // The TSC-deadline timer fires once; re-arm it for the next tick. Only the
    // boot CPU runs in this mode; application processors keep the periodic
    // LAPIC timer, which rearms itself in hardware.
    if TIMER_MODE.load(Ordering::Relaxed) && crate::percpu::cpu_index() == crate::percpu::BOOT_CPU {
        arm_tsc_deadline();
    }
    // Ring deadlines are decided here and finalised by a thread.
    crate::ring::on_tick();
}

/// Return the number of periodic ticks since boot.
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Acquire)
}

/// Configured periodic tick rate in hertz.
pub fn tick_hz() -> u32 {
    TICK_HZ.load(Ordering::Acquire)
}

/// The calibrated TSC frequency in hertz, or zero before calibration.
pub fn tsc_hz() -> u64 {
    TSC_HZ.load(Ordering::Acquire)
}

/// Return nanoseconds since boot, monotonically.
pub fn now_ns() -> u64 {
    if !READY.load(Ordering::Acquire) {
        return 0;
    }
    let tsc = cpu::rdtsc();
    let boot = BOOT_TSC.load(Ordering::Acquire);
    let hz = TSC_HZ.load(Ordering::Acquire);
    let ns = ns_from_ticks(tsc.saturating_sub(boot), hz);

    let mut last = LAST_NS.load(Ordering::Relaxed);
    loop {
        if ns <= last {
            return last;
        }
        match LAST_NS.compare_exchange_weak(last, ns, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return ns,
            Err(previous) => last = previous,
        }
    }
}

/// Result of the 100 ms timer gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(feature = "selftest")]
pub struct SelfTest {
    /// Clock value at the start.
    pub start_ns: u64,
    /// Clock value at the end.
    pub end_ns: u64,
    /// Ticks observed during the interval.
    pub tick_delta: u64,
    /// Whether every sample was non-decreasing.
    pub monotonic: bool,
    /// Whether the clock advanced by at least [`SELF_TEST_NS`].
    pub advanced: bool,
}

#[cfg(feature = "selftest")]
impl SelfTest {
    /// Return `true` when every acceptance condition holds.
    pub fn passed(&self) -> bool {
        self.advanced && self.monotonic && self.tick_delta >= SELF_TEST_MIN_TICKS
    }
}

/// Busy-wait for 100 ms while checking that ticks advance and time never moves
/// backwards. Interrupts must be enabled before calling.
#[cfg(feature = "selftest")]
pub fn self_test() -> SelfTest {
    let start_ns = now_ns();
    let start_ticks = ticks();
    let mut last = start_ns;
    let mut monotonic = true;
    let mut now = start_ns;
    while now.saturating_sub(start_ns) < SELF_TEST_NS {
        now = now_ns();
        if now < last {
            monotonic = false;
        }
        last = now;
        core::hint::spin_loop();
    }
    let end_ns = now_ns();
    SelfTest {
        start_ns,
        end_ns,
        tick_delta: ticks().saturating_sub(start_ticks),
        monotonic,
        advanced: end_ns.saturating_sub(start_ns) >= SELF_TEST_NS,
    }
}

/// Enable the HPET main counter and return whether it is usable.
fn setup_hpet(acpi: &AcpiInfo) -> bool {
    let Some(hpet) = acpi.hpet else {
        warn!(target: "time", "no HPET table; falling back to the PIT");
        return false;
    };
    if !hpet.base_address.is_memory() || hpet.base_address.address == 0 {
        warn!(target: "time", "HPET is not in memory space; falling back to the PIT");
        return false;
    }
    let Some(mapping) = mmio::ioremap(hpet.base_address.address, PAGE_SIZE, CacheType::Uncached)
    else {
        warn!(target: "time", "cannot map the HPET at {:#x}", hpet.base_address.address);
        return false;
    };
    let base = mapping.base();
    let capabilities = hpet_read64(base, HPET_GCAP);
    let period_fs = (capabilities >> 32) as u32;
    if !hpet_period_is_sane(period_fs) {
        warn!(
            target: "time",
            "HPET at {:#x} reports an implausible period {} fs; falling back to the PIT",
            hpet.base_address.address,
            period_fs
        );
        return false;
    }
    let config = hpet_read64(base, HPET_GCONF);
    hpet_write64(base, HPET_GCONF, config | HPET_ENABLE);
    HPET_BASE.store(base, Ordering::Release);
    HPET_PERIOD_FS.store(period_fs, Ordering::Release);
    *HPET_MAPPING.lock() = Some(mapping);
    info!(
        target: "time",
        "HPET enabled at {:#x}, period {} fs",
        hpet.base_address.address,
        period_fs
    );
    true
}

/// Read the HPET main counter as nanoseconds.
fn hpet_now_ns() -> Option<u64> {
    let base = HPET_BASE.load(Ordering::Acquire);
    let period = HPET_PERIOD_FS.load(Ordering::Acquire);
    if base == 0 || period == 0 {
        return None;
    }
    let ticks = hpet_read64(base, HPET_MAIN_COUNTER);
    Some(ns_from_hpet_ticks(ticks, period))
}

/// Read a 64-bit HPET register.
fn hpet_read64(base: u64, offset: u64) -> u64 {
    mmio::read64(base + offset)
}

/// Write a 64-bit HPET register.
fn hpet_write64(base: u64, offset: u64, value: u64) {
    mmio::write64(base + offset, value);
    mmio::write_fence();
}

/// The result of one calibration window.
struct Calibration {
    elapsed_ns: u64,
    tsc_delta: u64,
}

/// Run the LAPIC timer for one calibration window and measure the TSC delta.
fn calibrate(hpet: bool) -> Option<Calibration> {
    apic::timer_init_masked();
    let start_tsc = cpu::rdtsc();
    apic::timer_start_one_shot(u32::MAX);

    let elapsed_ns = if hpet {
        wait_10ms_hpet()?
    } else {
        wait_10ms_pit()
    };

    let end_tsc = cpu::rdtsc();
    let current = apic::timer_current();
    apic::timer_stop();
    if current == 0 {
        warn!(target: "time", "LAPIC timer expired during calibration");
        return None;
    }
    let elapsed_ticks = u32::MAX - current;
    let lapic_hz = hz_from_calibration(u64::from(elapsed_ticks), elapsed_ns)?;
    LAPIC_HZ.store(lapic_hz, Ordering::Release);
    Some(Calibration {
        elapsed_ns,
        tsc_delta: end_tsc.saturating_sub(start_tsc),
    })
}

/// Busy-wait for 10 ms using the HPET, returning the measured interval.
fn wait_10ms_hpet() -> Option<u64> {
    let start = hpet_now_ns()?;
    let mut now = start;
    while now.saturating_sub(start) < CALIBRATION_NS {
        now = hpet_now_ns()?;
    }
    Some(now - start)
}

/// Fall back to PIT channel 2 for a 10 ms delay.
fn wait_10ms_pit() -> u64 {
    // Gate channel 2 on, speaker off.
    let value = cpu::inb(0x61) & !0x02;
    cpu::outb(0x61, value | 0x01);
    // Channel 2, mode 0 (interrupt on terminal count), binary, lobyte/hibyte.
    cpu::outb(0x43, 0xB0);
    cpu::outb(0x42, PIT_10MS_COUNT as u8);
    cpu::outb(0x42, (PIT_10MS_COUNT >> 8) as u8);
    // Wait for the output pin to go high.
    while cpu::inb(0x61) & 0x20 == 0 {
        core::hint::spin_loop();
    }
    CALIBRATION_NS
}

/// Choose the TSC frequency from CPUID or the calibration window.
///
/// An invariant TSC is trusted directly: CPUID's frequency cannot have been
/// skewed by frequency scaling or a descheduled vCPU. Without it, a CPUID 0x15
/// frequency is only accepted when the calibration window agrees within a
/// factor of four.
fn detect_tsc_frequency(calibration: Calibration) -> Option<TscFrequency> {
    let measured = hz_from_calibration(calibration.tsc_delta, calibration.elapsed_ns);
    let invariant = crate::features::features().invariant_tsc;
    let selected = select_tsc_frequency(
        cpu::cpuid(0x15, 0),
        cpu::cpuid(0x16, 0),
        measured,
        invariant,
    )?;
    if selected.disputed {
        warn!(
            target: "time",
            "CPUID TSC frequency disagrees with the calibration; using {}",
            selected.frequency.hz
        );
    }
    Some(selected.frequency)
}
