# CentaurOS

CentaurOS is a from-scratch x86-64 operating system. The kernel is called
**Chiron** and is written in Rust (`no_std`) with a small amount of assembly,
booted by [Limine](https://limine-bootloader.org/).

The project is organised as a cargo workspace:

- `kernel/` — the Chiron kernel crate.
- `crates/` — host-testable `no_std` logic crates: `centaur-abi`,
  `centaur-acpi` (static ACPI tables), `centaur-cpu` (GDT/TSS/IDT encodings,
  trap frames, CPUID decoding), `centaur-font` (PSF parsing), `centaur-lock`
  (spin and IRQ locks), `centaur-log` (levels and record formatting),
  `centaur-mm` (addresses, frames, page tables, heap, VMAs), `centaur-rand`
  (ChaCha20 CSPRNG), `centaur-sched` (priority policy and timer wheel),
  `centaur-term` (ANSI SGR), and `centaur-time` (monotonic clock arithmetic).
- `xtask/` — build, test, run, and symbolization tooling.

This book documents the design decisions, architecture, and behaviour of the
system as it evolves. See `docs/adr/` for architecture decision records.
