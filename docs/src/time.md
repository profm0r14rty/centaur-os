# Time and timers

Chiron needs a monotonic clock for log timestamps, a periodic tick for future
scheduling, and a calibration reference for both. Phase 2 uses the TSC as the
monotonic clock, the HPET as the calibration reference (with the PIT as a
fallback), and the local APIC timer as the periodic interrupt source.

## ACPI, without AML

The bootloader supplies the RSDP. Chiron validates the RSDP checksum, walks the
XSDT (or RSDT on ACPI 1.0 systems), validates every table checksum, and parses
only the static tables it needs:

| Table | Used for |
| --- | --- |
| MADT (`APIC`) | local APIC address/id, I/O APIC, interrupt source overrides, NMI |
| HPET | HPET register base |
| MCFG | PCIe ECAM regions (recorded) |
| FADT (`FACP`) | PM timer port, flags, reset register, DSDT address |

There is **no AML interpreter**. `_CRS`, `_PRT`, `_OSI`, and every other AML
method are ignored. Devices whose resources are only described in AML will need
a future AML subset or platform-specific drivers. Static MADT/MCFG descriptions
are sufficient for the QEMU and PC platforms targeted by Phase 2.

## Clock sources

### TSC

`time::now_ns()` is derived from the TSC:

```text
ns = (rdtsc() - boot_tsc) * 1_000_000_000 / tsc_hz
```

The multiplication uses 128 bits and saturates rather than wrapping. A
compare-exchange on the last returned value clamps the result so it can never go
backwards, even if a future SMP implementation observes counters out of order.

The TSC frequency comes from:

1. `CPUID.0x15` (crystal clock × numerator / denominator), when all fields are
   non-zero;
2. a 10 ms calibration window against the HPET (or PIT);
3. `CPUID.0x16` base frequency as a last resort.

`CPUID.0x80000007:EDX[8]` says the TSC is invariant. When it is set, a CPUID
frequency is trusted directly: an invariant TSC cannot have been skewed by
frequency scaling or by a vCPU being descheduled. Without it, `CPUID.0x15` is
only accepted when the calibration window agrees within a factor of four; a
disagreeing value is logged and the measured frequency wins. The selection is
`centaur_cpu::select_tsc_frequency`, a pure function with host tests.

### HPET

The HPET main counter is enabled and read through the MMIO window. Its period
comes from the general-capabilities register in femtoseconds, so nanoseconds are

```text
ns = ticks * period_fs / 1_000_000
```

The period must be architectural (1..=100,000,000 fs). A disabled or unmapped
HPET often reads back all ones; that period is rejected and the PIT is used
instead. The HPET is a reference only. It is not the system clock, and no HPET
interrupt is routed; `-machine q35,hpet=off` boots through the PIT path.

### PIT fallback

When no HPET is present, PIT channel 2 is programmed for a 10 ms one-shot
delay. The same delay calibrates the LAPIC timer, and the TSC delta across the
delay supplies the TSC frequency.

### LAPIC timer

The local APIC timer starts masked in one-shot mode with a full 32-bit count.
After the calibration window the current count gives the timer frequency:

```text
lapic_hz = (initial_count - current_count) / elapsed_time
```

If `CPUID.1:ECX[24]` advertises TSC-deadline mode, the boot CPU uses it instead:
the LVT entry is set to TSC-deadline (`bits 18:17 == 10b`) and each tick arms
`IA32_TSC_DEADLINE` with `rdtsc() + tsc_hz / tick_hz`. The handler re-arms the
deadline after EOI. Application processors stay on the self-rearming periodic
LAPIC timer. Without TSC-deadline the boot CPU falls back to periodic mode with
a reload of `lapic_hz / tick_hz`. The default tick rate is 1000 Hz;
`timer::set_tick_hz` selects the mode and reprograms the hardware.

Every tick enters vector `0x40`, increments an atomic counter, and sends EOI to
the local APIC. The tick handler does not log, so a busy system does not flood
the console.

## Log timestamps

The logging sink asks `time::uptime_us()`, which is `now_ns() / 1000`. Records
emitted before the timer is calibrated show `0.000000`; from the first
calibrated record onward every line carries real uptime.

## Gate

The normal qtest boots, enables interrupts, and busy-waits for 100 ms while
sampling `now_ns()` and the tick counter. It requires:

* at least 50 ticks in 100 ms (TCG jitter makes the exact 1000 Hz unreliable),
* `now_ns()` to advance by at least 100 ms,
* every sample to be non-decreasing.

The markers are `QTEST: ticks ok` and `QTEST: monotonic ok`.
