# ADR-0006: Time sources

* Status: accepted
* Date: 2026-11-27
* Phase: 2

## Context

The kernel needs a cheap, monotonic nanosecond clock for log timestamps and
future scheduling, plus a periodic interrupt for timekeeping. The platform
offers three candidates:

* the Time-Stamp Counter (TSC), a per-CPU counter with a frequency that may or
  may not be invariant across P-state/C-state changes;
* the High Precision Event Timer (HPET), a memory-mapped counter with a
  femtosecond period and a small number of comparators;
* the legacy 8254 PIT, a slow I/O-port timer whose channel 2 can produce short
  calibrated delays.

The TSC is by far the cheapest to read (`RDTSC`), but its frequency must be
known. `CPUID.0x15` sometimes describes it; virtual machines and older CPUs
often leave the leaf zero. The HPET is accurate but each read is a cacheable
MMIO access. The PIT is too coarse and too slow to be a system clock.

## Decision

1. **The TSC is the monotonic system clock.** `now_ns()` converts TSC deltas
   with 128-bit arithmetic and clamps the result to the previous value.
2. **The TSC frequency comes from `CPUID.0x15` when it is complete, otherwise
   from a 10 ms calibration window.** `CPUID.0x16` is a last-resort
   approximation.
3. **The HPET is the calibration reference.** If no HPET exists, PIT channel 2
   supplies the same 10 ms window.
4. **The LAPIC timer is the periodic tick source**, calibrated in the same
   window as the TSC and defaulting to 1000 Hz.
5. **The invariant-TSC CPUID bit is logged but not relied upon.** The measured
   frequency is always used.
6. **The HPET is never the system clock and never raises interrupts** in
   Phase 2.

## Consequences

* A single `RDTSC` plus a multiply/divide gives nanosecond timestamps without
  MMIO.
* Calibration costs about 10 ms at boot and needs either an HPET or PIT.
* On CPUs without an invariant TSC, elapsed time can be distorted if the
  firmware changes the TSC rate. The boot log exposes the flag so this is
  visible; Phase 3+ can add a watchdog/recalibration policy.
* The monotonic clamp hides out-of-order reads at the cost of occasionally
  returning a repeated nanosecond value.
* The HPET remains available for finer-grained delays and future clocksource
  selection.

## Alternatives considered

* **HPET as the system clock.** Rejected: two volatile MMIO reads per timestamp
  are far more expensive than `RDTSC`, and the HPET comparator count is small.
* **PIT as the system clock.** Rejected: 1.193 MHz resolution, I/O-port access,
  and only a 16-bit counter.
* **Assume invariant TSC unconditionally.** Rejected: the kernel would silently
  produce wrong time on CPUs or hypervisors that do not set the bit.
* **Require `CPUID.0x15`.** Rejected: QEMU/TCG and older hardware report zero.
