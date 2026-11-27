# CentaurOS

A from-scratch x86-64 operating system. The kernel is called **Chiron** and is
written in Rust (`no_std`) with a little assembly, booted by Limine.

## Vision

CentaurOS is an exercise in building a complete, modern operating system from
first principles: a microkernel-oriented design, a clean userspace ABI, real
memory protection, and a self-hosted toolchain — no inherited Unix baggage.
Correctness and auditability come before cleverness or performance.

## Status

Phase 3 (memory management). The kernel builds, boots under Limine on both UEFI
and BIOS, brings up a multiplexed serial + framebuffer console, and now owns the
machine's memory:

- a bitmap physical frame allocator fed from Limine's memory map, with
  double-free detection, zero-on-alloc, and deferred bootloader reclamation;
- a four-level page-table implementation with 1 GiB/2 MiB huge pages, splitting,
  TLB invalidation, PAT cache types, and W^X enforced by the permission type;
- its own PML4 (kernel text RX, rodata R+NX, data/bss RW+NX), a write-combining
  framebuffer window, and a guarded kernel-stack region for IST/RSP0;
- a slab + page-run kernel heap behind `GlobalAlloc`, with debug poisoning,
  red zones, leak counters, and a 10 s stress test;
- user address spaces with a VMA tree, demand-zero anonymous pages, and
  `copy_from_user`/`copy_to_user` protected by SMAP `STAC`/`CLAC` and an
  `.ex_table` fixup so bad pointers return `EFAULT`.

On top of the Phase 1/2 console, logging, locking, panic, CPU, interrupt, ACPI,
timer, and RNG work, `qtest` now covers the normal boot, a deliberate panic, the
double-fault gate, a write to a read-only page (`#PF` error 0x3), and a guarded
kernel-stack overflow.

## Layout

- `kernel/` — the Chiron kernel crate (`chiron`).
- `crates/` — host-testable `no_std` crates: `centaur-abi`, `centaur-acpi`,
  `centaur-cpu`, `centaur-font`, `centaur-lock`, `centaur-log`, `centaur-mm`
  (addresses, frames, page tables, heap, VMAs), `centaur-rand`, `centaur-term`,
  and `centaur-time`.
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
cargo xtask qtest   # normal, panic, double-fault, ro-page, stack-overflow
cargo xtask symbolize 0xffffffff80003fcb  # resolve a panic address
```

## License

Dual-licensed under MIT OR Apache-2.0 (see `LICENSE-MIT` and `LICENSE-APACHE`).
