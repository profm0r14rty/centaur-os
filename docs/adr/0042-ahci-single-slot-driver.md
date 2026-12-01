# ADR 0042: AHCI as a single-slot, bounce-buffered block device

- Status: accepted (MG R8.3 implements it)
- Date: 2026-12-01
- Builds on: ADR-0012 (PCIe ECAM and MSI), ADR-0040 (guarded MMIO mappings),
  the `centaur_block::BlockDevice` interface

## Context

R8.3 needs SATA storage on real machines and on QEMU's ICH9, with one driver
that CFS can mount. AHCI offers 32 command slots, native command queueing,
per-port command lists, 64-bit DMA, and MSI/MSI-X. The block layer is
synchronous and already serialises calls through the driver's own lock, so the
extra concurrency would buy latency the file system cannot use yet.

Two details in the HBA are easy to get wrong:

1. `PxSIG` is not a static register. It reads `0xFFFFFFFF` until the FIS
   receive engine has seen the device's first device-to-host FIS. Enumerating
   with `PxSIG` before enabling `FRE` classifies every device as unknown.
2. The PRDT data-byte-count field is encoded as `bytes - 1`. Writing `bytes`
   transfers one byte too many and corrupts the next sector.

## Decision

1. **Class match, not a vendor table.** Mass storage / SATA / AHCI
   (`01:06:01`) binds ICH9, AMD, and third-party HBAs. A driver that finds no
   ATA device on one controller returns `false`, so a second controller with a
   disk is still probed.
2. **Signature after the FIS engine starts.** Ports are filtered by
   `PxSSTS.DET == 3` and `IPM == 1`; the driver then installs the command list
   and FIS area, sets `FRE`, `ST`, and waits for `PxIS.DHRS` or a signature that
   is no longer all ones before deciding ATA vs ATAPI.
3. **One command slot, one bounce buffer.** All I/O is copied through a 32 KiB
   physically contiguous buffer and split into up to eight 4 KiB PRDT entries.
   Slot 0 is the only slot used. NCQ is not enabled.
4. **MSI is an optimisation, polling is the contract.** Completion is always
   observed through `PxCI` with a 2 s deadline. When MSI is available the
   handler clears `PxIS` and wakes the polling thread, making the same loop
   return immediately. A platform without MSI works unchanged.
5. **512-byte logical sectors only.** A device that reports 4 KiB logical
   sectors is skipped and logged. The block layer and CFS assume 512-byte
   sectors today; pretending otherwise would break every LBA calculation.
6. **`root=ahci` (alias `sata`).** The block registry gains a third device and
   the command-line parser maps the name to it. `disk` stays the virtio alias.

## Consequences

- Throughput is bounded by one in-flight command and the bounce copy. That is
  far above what the current page cache and CFS need, and it keeps the error
  path trivial.
- A 4 KiB-native disk is not usable until the block layer grows a block-size
  abstraction.
- The first controller with an ATA device owns the single `INSTANCE`. Hot-plug
  and multi-disk enumeration are future work; additional controllers are
  reported as attached without replacing the live device.
- The signature wait uses a bounded spin during probe, before timer ticks are
  needed. It is 20M iterations, enough for a slow link and short enough not to
  hang a broken port.
- QEMU's q35 CD-ROM is ATAPI. The driver stops that port and moves on, which is
  why `ahci` qtest adds an explicit controller instead of relying on the
  built-in one.
