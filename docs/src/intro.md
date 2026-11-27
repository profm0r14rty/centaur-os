# CentaurOS

CentaurOS is a from-scratch x86-64 operating system. The kernel is called
**Chiron** and is written in Rust (`no_std`) with a small amount of assembly,
booted by [Limine](https://limine-bootloader.org/).

The project is organised as a cargo workspace:

- `kernel/` — the Chiron kernel crate.
- `crates/` — host-testable `no_std` logic crates: `centaur-abi` (syscall
  numbers, errors, shared structs), `centaur-acpi` (static ACPI tables),
  `centaur-cap` (capability handles, rights, handle table),
  `centaur-block` (device-agnostic block interface), `centaur-cpu`
  (GDT/TSS/IDT encodings, trap frames, CPUID decoding), `centaur-elf`
  (bounds-checked ELF64 parser), `centaur-font` (PSF parsing), `centaur-input`
  (PS/2 scancodes, keymap, repeat, event queue), `centaur-lock` (spin and IRQ
  locks), `centaur-log` (levels and record formatting), `centaur-mm`
  (addresses, frames, page tables, heap, VMAs), `centaur-nvme` (command
  encoding and PRP planning), `centaur-pci` (configuration space, BARs,
  capabilities, driver registry), `centaur-rand` (ChaCha20 CSPRNG),
  `centaur-sched` (priority policy and timer wheel), `centaur-term` (ANSI SGR),
  `centaur-time` (monotonic clock and CMOS RTC arithmetic),
  `centaur-fs` (CentaurFS: CoW B+tree, extents, snapshots, scrub),
  `centaur-vfs` (capability-relative VFS, tmpfs, and cpio initramfs), and
  `centaur-virtio` (feature negotiation, split queues, virtio-blk requests).
- `tools/` — host `mkfs-centaurfs` and `cfsck` binaries.
- `userland/` — `centaurlib` (the userland runtime) and `init` (PID 1).
- `xtask/` — build, test, run, and symbolization tooling.

This book documents the design decisions, architecture, and behaviour of the
system as it evolves. See `docs/adr/` for architecture decision records.
