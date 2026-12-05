<p align="center">
  <a href="https://github.com/profm0r14rty/centaur-os">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/brand/logo-light.svg">
      <source media="(prefers-color-scheme: light)" srcset="assets/brand/logo-dark.svg">
      <img src="assets/brand/logo-dark.svg" width="220" alt="CentaurOS logo">
    </picture>
  </a>
</p>

<h1 align="center">CentaurOS</h1>

<p align="center"><strong>A capability-based x86-64 operating system, built from scratch in Rust.</strong></p>

<p align="center">
  <a href="https://github.com/profm0r14rty/centaur-os/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/profm0r14rty/centaur-os/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://profm0r14rty.github.io/centaur-os/"><img alt="Docs" src="https://github.com/profm0r14rty/centaur-os/actions/workflows/docs.yml/badge.svg"></a>
  <a href="LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg"></a>
  <a href="https://github.com/profm0r14rty/centaur-os/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/profm0r14rty/centaur-os?include_prereleases&label=release"></a>
</p>

---

## Demo

<!-- The real boot-to-shell recording goes here once it exists. Do not add a
     placeholder or a poster image; the brand assets in assets/brand/ are final. -->
A recorded boot-to-shell demo will be added here once a real recording exists.

## Why CentaurOS

CentaurOS replaces POSIX ambient authority with capability handles, so a
process can only touch the objects it was explicitly given. It is built from
first principles as a small Rust kernel plus host-testable `no_std` crates,
with every layer meant to be read, tested, and audited. The goal is a complete
system — boot, memory, scheduling, filesystems, networking, userland, and
tooling — that you can understand end to end.

## Features

| Area | What is there |
| --- | --- |
| **Capability security** | [64-bit](docs/src/capabilities.md) `(index, generation)` handles with rights that can only shrink; no global root, raw pid, or fd table. See [Capabilities](docs/src/capabilities.md). |
| **Processes and SMP** | Preemptive three-class scheduler, per-CPU run queues, work stealing, IPIs, and TLB shootdown. See [Scheduling](docs/src/scheduler.md). |
| **Memory** | Bitmap frame allocator, four-level paging with huge pages, guarded stacks, slab heap, demand-zero VMAs, and SMAP-safe usercopy. See [Memory](docs/src/memory.md). |
| **CentaurFS** | Copy-on-write B+tree, CRC32C Merkle checksums, extents, snapshots, and a write-back page cache. See [CentaurFS](docs/src/centaurfs.md). |
| **IPC and rings** | Channels that move capabilities, signals, futexes, VMOs, and async submission/completion rings. See [IPC](docs/src/ipc.md). |
| **Networking** | virtio-net, ARP, IPv4, ICMP, UDP, DHCP, DNS, and RFC 9293 TCP with NewReno, sockets as capabilities. See [Networking](docs/src/networking.md). |
| **Userland** | PID 1, service manager, manifests and policy, `centaurlib`, a typed shell, and core utilities. See [Userland](docs/src/userland.md). |
| **Observability** | Hoofprint fixed [32-byte](docs/src/tracing.md) events in per-CPU lock-free rings, a panic flight recorder, and a `trace` tool with Chrome output. See [Tracing](docs/src/tracing.md). |
| **Verification** | Boot tests for every subsystem, negative isolation tests, fuzzing, Miri, `cargo deny`/`audit`, and an unsafe inventory. See [Testing](docs/src/developer/testing.md). |

## Quickstart

Download the latest ISO from the
[releases page](https://github.com/profm0r14rty/centaur-os/releases/latest),
then boot it:

```sh
qemu-system-x86_64 -M q35 -m 512M -cdrom centaur-os-v0.1.0-x86_64.iso -boot d -serial stdio
```

Write it to a USB stick (check the device with `lsblk` first — this erases it):

```sh
sudo dd if=centaur-os-v0.1.0-x86_64.iso of=/dev/sdX bs=4M status=progress conv=fsync
```

The ISO is a hybrid BIOS+UEFI image. Disable Secure Boot on real hardware. See
[Installation](docs/INSTALL.md) for VirtualBox, VMware, OVMF, and firmware
notes, or [docs/src/quickstart.md](docs/src/quickstart.md) for the source
build.

## Architecture

```mermaid
flowchart LR
    subgraph Userland
        Init["PID 1 / init"]
        Shell["shell + utilities"]
        Lib["centaurlib"]
    end
    subgraph Chiron["Chiron kernel"]
        Sys["syscall + ring entry"]
        Cap["capabilities"]
        Sched["per-CPU scheduler"]
        Mem["paging + heap"]
        VFS["VFS / CentaurFS"]
        Net["TCP/IP"]
        Drv["PCI, virtio, NVMe, PS/2"]
    end
    subgraph Hardware
        CPU["x86-64 CPUs"]
        Dev["disk, NIC, input, timers"]
    end
    Lib --> Sys
    Init --> Lib
    Shell --> Lib
    Sys --> Cap
    Sys --> Sched
    Sys --> Mem
    Sys --> VFS
    Sys --> Net
    Net --> Drv
    VFS --> Drv
    Drv --> Dev
    Sched --> CPU
    Mem --> CPU
```

More detail: [Architecture overview](docs/src/architecture.md) and the
[Boot walkthrough](docs/src/boot-flow.md) from power-on to the shell prompt.

## Benchmarks

All numbers below are from one TCG (software-emulated) QEMU run on the host
recorded in [docs/benchmarks.md](docs/benchmarks.md). They are regression
trends, not bare-metal claims. KVM and native hardware differ.

| Metric | Result | Unit |
| --- | ---: | --- |
| [Null syscall](docs/benchmarks.md) | 185 | ns |
| [Context switch](docs/benchmarks.md) | 1.63 | µs |
| [Demand-zero page fault](docs/benchmarks.md) | 6.96 | µs |
| [Async ring NOP](docs/benchmarks.md) | 370 | ns |
| [CentaurFS sequential read (virtio-blk)](docs/benchmarks.md) | 226 | MiB/s |
| [CentaurFS sequential write (virtio-blk)](docs/benchmarks.md) | 80 | MiB/s |
| [TCP loopback](docs/benchmarks.md) | 46 | MiB/s |
| [Boot to init](docs/benchmarks.md) | 1.72 | s |
| [Tracing disabled](docs/benchmarks.md) | 9 | cycles/call |
| [Tracing enabled](docs/benchmarks.md) | 167 | cycles/call |

Reproduce with `cargo xtask bench --runs 5`; the methodology and p99 values are
in [docs/benchmarks.md](docs/benchmarks.md) and
[docs/src/benchmarks.md](docs/src/benchmarks.md).

## Repository map

| Path | Contents |
| --- | --- |
| `kernel/` | The Chiron kernel: boot, arch, memory glue, drivers, syscalls. |
| `crates/` | Host-testable `no_std` crates: ABI, MM, scheduler, FS, VFS, net, IPC, rings, security, tracing. |
| `userland/` | `centaurlib`, PID 1 (`init`), shell, and core utilities. |
| `tools/` | Host `mkfs-centaurfs` and `cfsck`. |
| `xtask/` | Build, test, run, docs, benchmark, and release tooling. |
| `docs/` | mdBook chapters, ADRs, security documents, install guide. |
| `targets/` | Custom kernel and userland target specifications. |
| `boot/` | Limine configuration. |

## Build from source

Requirements: the pinned Rust nightly (from `rust-toolchain.toml`), QEMU, OVMF,
xorriso, mtools, and Limine 12.11.1.

```sh
git clone https://github.com/profm0r14rty/centaur-os.git
cd centaur-os
cargo xtask check       # fmt, clippy, host tests, kernel build, product-check
cargo xtask run         # build the product ISO and boot it (UEFI)
cargo xtask iso --test  # development/test image with the self-test driver
cargo xtask qtest       # boot/test matrix (product cases use the product ISO)
```

See [Build from source](docs/src/developer/build.md),
[Testing](docs/src/developer/testing.md), and
[Debugging with gdb](docs/src/developer/gdb.md).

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
- [x] Phase 9 — v0.1.0 userland, async runtime, manifests, shell
- [x] Phase 10 — SMP, per-CPU run queues, IPIs, TLB shootdown
- [x] Phase 11 — networking, TCP, socket capabilities
- [x] Phase 12 — KASLR, canaries, negative tests, fuzzing, threat model
- [x] Phase 13 — Hoofprint tracing, flight recorder, benchmarks
- [x] Phase 14 — documentation site, branding, release engineering
- [ ] IOMMU confinement for DMA devices
- [ ] Per-path capability objects and a package manager
- [ ] Self-hosted build and bare-metal hardware matrix

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) and the
[developer guide](docs/src/developer/build.md). Small, tested changes with a
clear rationale are best. Security reports should follow [SECURITY.md](SECURITY.md).

## License

Dual-licensed under MIT OR Apache-2.0. See [LICENSE-MIT](LICENSE-MIT) and
[LICENSE-APACHE](LICENSE-APACHE). The bundled PSF font is covered by
[assets/LICENSE-terminus.txt](assets/LICENSE-terminus.txt).

## Acknowledgements

- [Limine](https://limine-bootloader.org/) for the bootloader, protocol, and
  KASLR/SMP support.
- The [OSDev wiki](https://wiki.osdev.org/) for the hardware and boot
  references.
- [Writing an OS in Rust](https://os.phil-opp.com/) by Philipp Oppermann for
  the paging, allocator, and interrupt groundwork that many Rust kernels learn
  from.
- The [Rust OSDev community](https://rust-osdev.com/) and the maintainers of
  `bootloader`, `linked-list-allocator`, `x86_64`, and the other crates whose
  ideas informed this implementation.
