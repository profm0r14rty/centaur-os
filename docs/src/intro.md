# CentaurOS

CentaurOS is a from-scratch x86-64 operating system. The kernel is called
**Chiron** and is written in Rust (`no_std`) with a small amount of assembly.
It boots on BIOS and UEFI machines through [Limine](https://limine-bootloader.org/),
runs preemptive threads on every CPU, and exposes a capability-based userspace
instead of Unix ambient authority.

The project is deliberately built from first principles. There is no inherited
Unix kernel, no global file descriptor table, and no ambient root directory. A
process can only act on an object for which it holds a capability handle, and a
handle can only lose rights, never gain them.

```mermaid
flowchart LR
    subgraph Userland
        Init["PID 1 / init"]
        Shell["shell + core utilities"]
        Services["services: logd, chttpd"]
        Lib["centaurlib runtime"]
    end

    subgraph Kernel["Chiron kernel"]
        Sys["syscall + ring entry"]
        Cap["capability tables"]
        Sched["per-CPU scheduler"]
        Mem["paging + heap"]
        VFS["VFS / CentaurFS"]
        Net["TCP/IP stack"]
        Drivers["PCI, virtio, NVMe, PS/2"]
    end

    subgraph Hardware
        CPU["x86-64 CPUs"]
        Devices["disk, NIC, input, timers"]
    end

    Lib --> Sys
    Init --> Lib
    Shell --> Lib
    Services --> Lib
    Sys --> Cap
    Sys --> Sched
    Sys --> Mem
    Sys --> VFS
    Sys --> Net
    Net --> Drivers
    VFS --> Drivers
    Drivers --> Devices
    Sched --> CPU
    Mem --> CPU
```

## What makes it different

- **Capabilities, not file descriptors.** Files, VMOs, channels, sockets,
  processes, input devices, rings, and tracing are all kernel objects reached
  through 64-bit `(index, generation)` handles with an explicit rights mask.
- **A host-testable core.** Memory management policy, the scheduler, the
  filesystem, the network stack, the shell parser, and the ABI live in
  `no_std` crates under `crates/` with unit, property, and Miri tests. The
  kernel is thin glue around them.
- **Safety is measurable.** `cargo xtask audit-unsafe` inventories every
  `unsafe` block, `cargo xtask qtest` boots the real image and checks the
  serial log plus the QEMU exit code, and CI runs Miri, fuzzing, `cargo deny`,
  and `cargo audit`.
- **Observability in the hot path.** Hoofprint writes fixed 32-byte events into
  per-CPU lock-free rings, and a panic flight recorder survives a reboot. The
  disabled path is one load and one predictable branch.

## Where to go next

- [Quickstart](./quickstart.md) boots the release ISO in one QEMU command.
- [Architecture overview](./architecture.md) shows how the pieces fit.
- [Boot walkthrough](./boot-flow.md) follows the real code from power-on to the
  shell prompt.
- [System calls and ABI](./syscalls.md) and the generated
  [syscall reference](./syscall-reference.md) document the kernel boundary.
- [Benchmarks](./benchmarks.md) records measured numbers with the methodology.

## Repository map

- `kernel/` — the Chiron kernel crate.
- `crates/` — host-testable `no_std` logic crates: `centaur-abi`,
  `centaur-acpi`, `centaur-alloc`, `centaur-async`, `centaur-block`,
  `centaur-cap`, `centaur-cpu`, `centaur-elf`, `centaur-font`, `centaur-fs`,
  `centaur-input`, `centaur-ipc`, `centaur-lock`, `centaur-log`,
  `centaur-manifest`, `centaur-mm`, `centaur-net`, `centaur-nvme`,
  `centaur-pci`, `centaur-rand`, `centaur-ring`, `centaur-sched`,
  `centaur-sec`, `centaur-shell-core`, `centaur-term`, `centaur-time`,
  `centaur-trace`, `centaur-vfs`, and `centaur-virtio`.
- `userland/` — `centaurlib` (the userspace runtime), PID 1 (`init`), and the
  core utilities and shell.
- `tools/` — host-side `mkfs-centaurfs` and `cfsck`.
- `xtask/` — build, test, run, documentation, and release tooling.
- `docs/` — this book, the design notes, the security documents, and the ADRs.

## Status

CentaurOS is at **v0.1.0** (Phase 14). It boots on QEMU with BIOS and UEFI,
supports SMP, runs a capability-based userland with a typed shell, mounts a
copy-on-write filesystem, implements its own TCP/IP stack, and ships tracing,
fuzzing, hardening, and benchmark infrastructure. It targets QEMU and generic
x86-64 PCs; bare-metal support is an explicit goal, but the hardware matrix is
still narrow. See the [FAQ](./faq.md) for honest limitations.
