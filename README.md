# CentaurOS

A from-scratch x86-64 operating system. The kernel is called **Chiron** and is
written in Rust (`no_std`) with a little assembly, booted by Limine.

## Vision

CentaurOS is an exercise in building a complete, modern operating system from
first principles: a microkernel-oriented design, a clean userspace ABI, real
memory protection, and a self-hosted toolchain — no inherited Unix baggage.
Correctness and auditability come before cleverness or performance.

## Status

Phase 1 (console, logging, panic). The kernel builds, boots under Limine on
both UEFI and BIOS, and brings up a multiplexed serial + framebuffer console.
It has a levelled logger, a PSF1/PSF2 font parser, ANSI SGR colours, spin and
IRQ-safe locks, and a panic handler with a frame-pointer backtrace. `qtest`
covers both a normal boot and a deliberate panic.

## Layout

- `kernel/` — the Chiron kernel crate (`chiron`).
- `crates/` — host-testable `no_std` crates: `centaur-abi`, `centaur-font`,
  `centaur-lock`, `centaur-log`, and `centaur-term`.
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
cargo xtask qtest   # headless boot + panic smoke tests
cargo xtask symbolize 0xffffffff80003fcb  # resolve a panic address
```

## License

Dual-licensed under MIT OR Apache-2.0 (see `LICENSE-MIT` and `LICENSE-APACHE`).
