# CentaurOS

A from-scratch x86-64 operating system. The kernel is called **Chiron** and is
written in Rust (`no_std`) with a little assembly, booted by Limine.

## Vision

CentaurOS is an exercise in building a complete, modern operating system from
first principles: a microkernel-oriented design, a clean userspace ABI, real
memory protection, and a self-hosted toolchain — no inherited Unix baggage.
Correctness and auditability come before cleverness or performance.

## Status

Phase 2 (CPU setup, interrupts, time). The kernel builds, boots under Limine on
both UEFI and BIOS, and brings up a multiplexed serial + framebuffer console.
On top of the Phase 1 console, logging, locking, and panic support it now has:

- a fixed GDT/TSS layout, 256-gate IDT, per-exception IST stacks, and a common
  assembly trap entry that saves a `repr(C)` `TrapFrame`;
- recoverable `int3`/`#DE` self-tests, a real double-fault test on IST1, and
  full diagnostics for `#PF`, `#DF`, and `#MC`;
- static ACPI table parsing (no AML), 8259 shutdown, xAPIC/x2APIC, and I/O APIC
  redirection with interrupt-source overrides;
- a TSC-based monotonic clock calibrated against the HPET (PIT fallback), a
  1000 Hz LAPIC tick, and a ChaCha20 CSPRNG seeded from hardware randomness and
  TSC jitter.

`qtest` covers a normal boot (traps, timer, RNG), a deliberate panic, and the
double-fault path.

## Layout

- `kernel/` — the Chiron kernel crate (`chiron`).
- `crates/` — host-testable `no_std` crates: `centaur-abi`, `centaur-acpi`,
  `centaur-cpu`, `centaur-font`, `centaur-lock`, `centaur-log`, `centaur-rand`,
  `centaur-term`, and `centaur-time`.
- `xtask/` — build, test, run, and symbolization tooling.
- `targets/` — the custom `x86_64-centaur-kernel` target spec.
- `docs/` — the mdBook and architecture decision records (ADRs).

## Development

Requires a pinned Rust nightly (see `rust-toolchain.toml`), QEMU, OVMF,
xorriso, mtools, and Limine (default location `/usr/share/limine`, overridable
with `LIMINE_DIR`).

```sh
cargo xtask check   # fmt --check, clippy, host tests, kernel build
cargo xtask iso     # build a hybrid BIOS+UEFI ISO
cargo xtask run     # boot under QEMU (UEFI by default; --bios for legacy)
cargo xtask qtest   # normal, panic, and double-fault smoke tests
cargo xtask symbolize 0xffffffff80003fcb  # resolve a panic address
```

## License

Dual-licensed under MIT OR Apache-2.0 (see `LICENSE-MIT` and `LICENSE-APACHE`).
