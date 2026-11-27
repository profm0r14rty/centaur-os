# ADR-0012: PCIe ECAM discovery and message-signalled interrupts

- Status: accepted
- Date: 2026-11-27
- Phase: 6

## Context

Phase 6 needs to find devices on a QEMU `q35` machine and on real hardware. The
two configuration-space mechanisms are the legacy `0xCF8`/`0xCFC` port pair and
PCI Express ECAM described by the ACPI MCFG table. QEMU's MCFG window covers
256 buses (256 MiB), most of which do not exist; on real hardware the window
can be much larger.

Devices also need interrupts. Legacy INTx routing depends on firmware tables
that Chiron does not interpret, while MSI/MSI-X delivers a vector directly to
the local APIC and is what modern virtio and NVMe use.

## Decision

1. **Prefer MCFG ECAM, keep legacy as a fallback.** The same
   `centaur_pci::ConfigSpace` decoder consumes bytes from either path. If no
   MCFG entry exists, reads and writes go through `0xCF8`/`0xCFC`.
2. **Map ECAM one bus at a time, lazily.** A 1 MiB bus window is mapped
   uncached the first time a function on that bus is touched. This avoids
   building a 256 MiB page-table range at boot and keeps the virtual device
   window bounded.
3. **Enumerate recursively with hard bounds.** Follow PCI-to-PCI bridges'
   secondary/subordinate ranges with a visited-bus set and a depth limit of 8.
4. **Size BARs with probe-write-restore.** Disable decode, write all ones,
   read the mask, restore, and compute the power-of-two size. A 64-bit BAR is
   probed as a unit. Enable memory/I/O decode and bus mastering afterwards.
5. **Use MSI-X when present, MSI otherwise.** Allocate vectors from
   `0x50..=0x5F`, register a handler first, then program the capability. Report
   `MsiKind::Legacy` when neither exists; block drivers fall back to bounded
   polling rather than an unprogrammed I/O APIC pin.
6. **Reserve physical page zero.** Some DMA engines treat address zero as "no
   buffer". The frame allocator's self-test still exercises frame zero; the
   reservation happens immediately afterwards.
7. **Walk capability lists with a cycle bitmap, not an increasing-pointer
   rule.** QEMU's virtio devices link MSI-X first and vendor capabilities below
   it. Rejecting backwards links silently loses the modern transport.

## Consequences

- A malformed capability list or bridge hierarchy terminates instead of
  hanging the boot.
- ECAM mapping is incremental; a device on an unused bus costs nothing.
- The legacy path is compiled into the kernel but not exercised by the QEMU
  q35 gate (QEMU always provides MCFG). Removing MCFG from the test machine or
  adding a forced-legacy feature would exercise it.
- MSI-X table entries all point at the same vector for a function. Drivers that
  need per-queue vectors must allocate and program them individually; the
  current virtio-blk and NVMe drivers use one vector.
- Bus mastering is enabled for every enumerated function. A device that must
  not DMA before a driver configures it should clear the bit in `attach`.

## Alternatives considered

- **Parse the I/O APIC's INTx routing from ACPI `_PRT`.** Requires an AML
  interpreter, which Phase 2 deliberately excluded. MSI/MSI-X avoids it.
- **Map the whole MCFG window at boot.** Simple, but 256 MiB of page tables for
  buses that may not exist, and worse on large real machines.
- **Treat a backwards-pointer list as malformed.** Correct for the
  PCI specification's "next capability" wording, but QEMU's real devices would
  then have no modern virtio capability.
