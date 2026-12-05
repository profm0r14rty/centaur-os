# ADR-0050: Keep multiprocessor boots in xAPIC mode

- Status: accepted
- Date: 2026-12-05

## Context

Since Phase R4 the kernel enables x2APIC on the bootstrap processor when
`CPUID.1:ECX[21]` is set. Limine releases each parked application processor by
writing its bootstrap entry through the memory-mapped local APIC. x2APIC mode
disables that MMIO interface. On some KVM hosts the release therefore faults
before the AP reaches `ap_entry`, and QEMU exits with a triple fault during
`SMP: cpu N ...`.

`-smp 4` boots were intermittently failing (six of ten `smp` repeats) while
`nox2apic` passed five of five on the same host and image. The failure was in
the bootloader hand-off, not in the kernel's per-CPU bring-up.

## Decision

- `apic::init` keeps the bootstrap processor in xAPIC mode whenever the MADT
  reports more than one enabled local APIC, and logs a warning.
- Single-CPU boots keep the x2APIC path, which the `cpu-max` qtest exercises.
- The `nox2apic` boot option remains an explicit override.
- Promoting every CPU to x2APIC after all APs are online is future work; it
  needs a per-CPU APIC mode and an IPI-driven promotion protocol.

## Consequences

- `-smp 4` boots use xAPIC and IPI destinations are limited to 8 bits. The
  kernel already warns that I/O APIC redirection entries cannot target ids above
  254; the local APIC timer and unicast IPIs still work.
- Large-APIC-ID machines lose x2APIC on multiprocessor boots until the
  promotion protocol lands.
- The qtest sweep is deterministic on KVM; the root cause is documented rather
  than hidden by retrying the case.
