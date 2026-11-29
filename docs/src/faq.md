# FAQ

## Is CentaurOS a Unix?

No. The syscall interface is deliberately small and capability-based. There is
no `fork`, no global `open`, no process-wide file descriptor table, and no
ambient root directory. POSIX compatibility is not a goal for v0.1.0.

## Is it a microkernel?

It is microkernel-*oriented*: services such as the shell, log service, and
network tools run in userspace, and the kernel exposes capabilities and IPC as
first-class objects. The kernel still contains drivers, filesystems, and the
TCP/IP stack in one address space. Do not call it a formally verified
microkernel.

## What hardware does it run on?

QEMU `q35` with BIOS (SeaBIOS) or UEFI (OVMF) is the tested configuration. The
drivers target virtio-blk, virtio-net, NVMe, PS/2 input, and PCIe. Real x86-64
hardware with those devices can boot with Secure Boot off, but the hardware
matrix is small and untested combinations are not supported.

## Does it support Secure Boot?

No. The bootloader and kernel are not signed. Disable Secure Boot on real
hardware.

## Can I run Linux binaries?

No. There is no Linux ABI, ELF loader for dynamically linked binaries, or
POSIX personality. CentaurOS userland is statically linked against
`centaurlib` and uses the CentaurOS ABI.

## Why Rust?

Memory safety, a strong type system, and a mature `no_std` ecosystem. The
kernel still contains `unsafe` where it touches hardware; the project counts
and documents every block rather than pretending it does not exist.

## Why Limine?

It already handles BIOS and UEFI, long mode, paging, the higher-half direct
map, KASLR relocation, the memory map, and SMP startup. Writing a bootloader
would add risk without teaching anything about the kernel. See
[ADR-0002](../adr/0002-bootloader-limine.md).

## Why a custom filesystem?

CentaurFS is small enough to audit end to end: a copy-on-write B+tree, CRC32C
Merkle checksums, extents, and retained-root snapshots. It is not a replacement
for ext4 or ZFS. See [CentaurFS](./centaurfs.md).

## Is it fast?

The numbers in [Benchmarks](../benchmarks.md) are real TCG measurements on one
host, not bare-metal claims. They are useful for trends and regressions. A null
syscall is roughly 185 ns and a context switch roughly 1.6 µs under TCG; KVM
and bare metal will differ.

## Is it secure?

It has a demonstrable isolation story: capabilities, SMEP/SMAP/NX/WP, KASLR,
stack canaries, checked user copies, negative tests, fuzzing, and a threat
model. It is not formally verified, has no IOMMU confinement, and trusts the
firmware and bootloader. See [Security overview](./security/overview.md).

## Can I contribute?

Yes. Read [CONTRIBUTING.md](https://github.com/profm0r14rty/centaur-os/blob/main/CONTRIBUTING.md)
and the [developer guide](./developer/build.md). Small, tested, reviewable
changes are preferred.

## Why "CentaurOS" and "Chiron"?

A centaur is a hybrid: a human mind on a horse's strength. Chiron was the
centaur who taught heroes. The kernel and userland are separate halves of one
system, and the name is a reminder that the boundary between them is the
interesting part.
