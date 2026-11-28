# CentaurOS

A from-scratch x86-64 operating system. The kernel is called **Chiron** and is
written in Rust (`no_std`) with a little assembly, booted by Limine.

## Screenshot

```text
centaur> centaurfetch
      /\      CentaurOS 0.1.0 (Chiron) x86_64
     /  \     uptime   0.8s
    / /\ \    memory   148mb / 401mb
   / /  \ \   cpu      x86_64
  /_/    \_\  procs    6
   CENTAUR    boot     2026-11-28 09:14:02

centaur> ls | where size > 1kb | sort-by name
+----------+-------+-------+
| name     | type  | size  |
+----------+-------+-------+
| big.log  | file  | 2.0kb |
| wide.dat | file  | 4.0kb |
+----------+-------+-------+
```

## Vision

CentaurOS is an exercise in building a complete, modern operating system from
first principles: a microkernel-oriented design, a clean userspace ABI, real
memory protection, and a self-hosted toolchain — no inherited Unix baggage.
Correctness and auditability come before cleverness or performance.

## Status

**Phase 12.** CentaurOS is now hardened and continuously verified. The kernel
is a KASLR-relocated static PIE with stack canaries, SMEP/SMAP/NX/WP, zero-on-
free frames, bounded usercopy, and a negative test suite that proves each
protection faults. Seven cargo-fuzz targets, Miri over every host-testable
crate, `cargo deny`/`cargo audit`, and a five-minute in-guest syscall fuzzer
run in CI. The threat model, unsafe inventory, and speculative-execution ADR
are in `docs/security/`.

The Phase 11 network stack remains: a virtio-net driver, Ethernet, ARP, IPv4,
ICMP, UDP, DHCP, DNS, and an RFC 9293 TCP implementation with NewReno and a
deterministic fault-injection simulator. Sockets are capabilities created
from a manifest-granted `Net` capability. The userland adds `ifconfig`,
`ping`, `fetch`, `ncat`, and `chttpd`.

The Phase 9/10 userland foundation remains: PID 1, a service manager with
capability manifests and policy, a log service, an async runtime, a typed
shell, per-CPU scheduling, and the core utilities. The kernel builds, boots
under Limine on both UEFI and BIOS, owns the machine's memory, and runs
preemptive threads:

- user processes load from `/bin` over capability-relative files, receive
  arguments and environment, and are policed by `/etc/policy.toml`;
- `centaurlib` provides a size-class heap over `vmo_map` pages, files and
  directories over caps, threads, a safe ring client, and a poll-based async
  executor driven by the ring;
- the shell passes typed values through pipelines, renders aligned ASCII
  tables, and drives external utilities through structured output;
- `centaurfetch`, `ed`, and the rest of the core utilities ship in the image;
- networking is capability-scoped: `Net` creates sockets, socket rights are
  `CONNECT`/`ACCEPT`/`SEND`/`RECV`/`BIND`/`LISTEN`, and both syscalls and ring
  operations reach the same kernel handlers.

The Phase 4 foundation remains:

- a `PerCpu` record reached through `IA32_GS_BASE`, with `current_thread()` and
  `cpu_id()` free of locks and an `IA32_KERNEL_GS_BASE` slot ready for `swapgs`;
- kernel threads with guarded stacks, a saved `RSP`, an optional address space,
  and a reserved FPU/XSAVE area;
- an assembly `switch_to` that saves RBX/RBP/R12-R15, switches stacks, updates
  `TSS.RSP0`, and writes `CR3` only when address spaces differ;
- a preemptive three-class round-robin scheduler (realtime, normal, idle) with
  time slices, aging, and a four-level timer wheel for `sleep_until`/`sleep_ms`;
- ticket spin locks and sleeping `Mutex`, `Semaphore`, `WaitQueue`, `Condvar`,
  `Once`, and `LazyLock` primitives, plus a debug lockdep-lite order checker.

The Phase 3 memory work remains the foundation:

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
timer, and RNG work, `qtest` covers normal boot (including 2000 cooperative
yields, scheduler fairness, 20-tick sleep accuracy, realtime preemption, and the
sleeping primitives), a deliberate panic, the double-fault gate, a write to a
read-only page (`#PF` error 0x3), a guarded kernel-stack overflow, and a
deliberate lock-order inversion under the lockdep build.

## Layout

- `kernel/` — the Chiron kernel crate (`chiron`).
- `crates/` — host-testable `no_std` crates: `centaur-abi`, `centaur-acpi`,
  `centaur-cpu`, `centaur-font`, `centaur-lock`, `centaur-log`, `centaur-mm`
  (addresses, frames, page tables, heap, VMAs), `centaur-rand`, `centaur-sched`
  (priority policy and timer wheel), `centaur-term`, and `centaur-time`.
- `userland/` — `centaurlib`, PID 1 (`init`), and the core utilities/shell.
- `xtask/` — build, test, run, and symbolization tooling.
- `targets/` — the custom `x86_64-centaur-kernel` target spec.
- `docs/` — the mdBook and architecture decision records (ADRs).

## Development

Requires a pinned Rust nightly (see `rust-toolchain.toml`), QEMU, OVMF,
xorriso, mtools, and Limine (default location `/usr/share/limine`, overridable
with `LIMINE_DIR`).

```sh
cargo xtask check   # fmt --check, clippy, host + loom tests, kernel build
cargo xtask iso     # build a hybrid BIOS+UEFI ISO
cargo xtask run     # boot under QEMU (UEFI by default; --bios for legacy)
cargo xtask qtest   # every case, including shell, power-init, and the async demo
cargo xtask loom    # model-check the ticket-lock protocol
cargo xtask symbolize 0xffffffff80003fcb  # resolve a panic address
```

## Roadmap

- [x] Phase 0 — toolchain, boot, ISO, qtest
- [x] Phase 1 — console, logging, panic diagnostics
- [x] Phase 2 — CPU, interrupts, ACPI, timers, RNG
- [x] Phase 3 — physical and virtual memory, user address spaces
- [x] Phase 4 — threads, scheduler, synchronization
- [x] Phase 5 — processes, capabilities, lifecycle
- [x] Phase 6 — PCI, PS/2 input, virtio-blk, NVMe, RTC, power
- [x] Phase 7 — capability-relative VFS, CentaurFS, snapshots
- [x] Phase 8 — channels, signals, futexes, VMOs, async rings
- [x] Phase 9 — **v0.1.0**: userland, async runtime, manifests/policy, shell,
      core utilities, docs
- [x] Phase 10 — SMP bring-up, per-CPU run queues, IPIs, TLB shootdown, soak
- [x] Phase 11 — networking, TCP, socket capabilities, network tools
- [x] Phase 12 — KASLR, stack canaries, negative tests, fuzzing, Miri, threat model
- [ ] Per-path capability objects
- [ ] A package manager and a self-hosted build

## License

Dual-licensed under MIT OR Apache-2.0 (see `LICENSE-MIT` and `LICENSE-APACHE`).
