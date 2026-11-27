# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Phase 0 foundation: pinned nightly toolchain, cargo workspace, custom
  `x86_64-centaur-kernel` target, and a bare `chiron` kernel.
- Limine boot integration: serial banner, memory map and HHDM dump, hybrid
  BIOS+UEFI ISO, QEMU runner, and a headless boot smoke test (`qtest`).
- CI (check + boot smoke test) and a docs (mdBook) workflow.
- Architecture decision records and project scaffolding files.
- Phase 1 console and diagnostics: `SpinLock`/`IrqSpinLock`, a full 16550
  serial driver with RX, runtime-filtered `error!`/`warn!`/`info!`/`debug!`/
  `trace!` logging, and a serial + framebuffer console multiplexer.
- Framebuffer text console with PSF1/PSF2 fonts, a cursor, scrolling by row
  copies, and the ANSI SGR subset (reset, bold, 16 foreground/background
  colours).
- Panic handler with a red banner, CPU id, location, frame-pointer backtrace,
  panic-in-panic protection, and QEMU failure exit; `cargo xtask symbolize`
  resolves backtrace addresses. `qtest` now covers a panic case.
- Boot-flow and console/logging book chapters plus ADR-0005 locking strategy.
- Phase 2 CPU setup: fixed GDT/TSS layout, 256-gate IDT, IST stacks for
  `#DF`/NMI/`#MC`, a macro-generated assembly trap entry, and a Rust
  dispatcher with `#PF`/`#DF`/`#MC` diagnostics. `qtest` gains `int3`, deliberate
  `#DE`, timer/RNG markers, and a real double-fault case.
- Phase 2 ACPI and interrupts: RSDP/XSDT/RSDT validation, MADT/HPET/MCFG/FADT
  parsing (no AML), 8259 remap-and-mask, xAPIC/x2APIC, spurious vector, I/O APIC
  redirection with interrupt-source overrides, and a fixed MMIO window.
- Phase 2 time: TSC frequency from CPUID 0x15 or HPET/PIT calibration, a
  monotonic `now_ns()`, a configurable 1000 Hz LAPIC tick, and real log
  timestamps.
- Phase 2 CPU features and randomness: CPUID feature decoding, `EFER.NXE`,
  `CR0.WP`, SMEP/SMAP/UMIP where present, an XSAVE/AVX record for Phase 4, and
  a ChaCha20 fast-key-erasure CSPRNG seeded from RDRAND/RDSEED plus TSC jitter.
- CPU/interrupt and time book chapters plus ADR-0006 time sources.
