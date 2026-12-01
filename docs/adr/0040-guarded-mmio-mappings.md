# ADR 0040: Guarded per-device MMIO mappings

- Status: accepted (MG R8.1 implements it)
- Date: 2026-12-01
- Supersedes: the fixed 4 MiB device window described in
  [ADR-0008](./0008-no-recursive-mapping.md) and the phase-3 note in
  `docs/src/cpu.md`
- Builds on: the kernel page-table API (`kernel/src/mm/paging.rs`)

## Context

The kernel used to map the standard 4 MiB APIC/IOAPIC/HPET physical hole at
`0xffff_c000_0000_0000` once, at boot, with the uncached memory type, and map
anything else on demand by bumping a global atomic. Three problems came with
that:

1. **No guard.** Device A and device B could end up in adjacent virtual pages.
   A driver that walked one register past its BAR read or wrote device B.
2. **No release.** The bump pointer never went backwards, so a detached driver
   leaked its virtual range forever, and there was no way to invalidate a
   mapping that hardware had just been hot-unplugged from.
3. **A fixed physical alias.** The 4 MiB hole was special-cased by a subtraction,
   which made "map this BAR" and "map this platform device" two different code
   paths and hid 64-bit BARs above 4 GiB behind a second path.

The local APIC is mapped before the kernel heap exists, so the replacement
cannot rely on `alloc`.

## Decision

1. **One window, no fixed physical alias.** `0xffff_c000_0000_0000` is 1 GiB of
   *virtual* address space owned by `mmio`. Every physical range — the LAPIC,
   each I/O APIC, the HPET, each ECAM bus, each virtio capability, each NVMe
   register window, each MSI-X table — is mapped into it on demand through
   `mmio::ioremap(physical, length, cache_type)`.
2. **One guard page on each side.** The new `centaur-mmio` crate hands out a
   span of `[guard][pages][guard]`; only the middle is mapped. Neighbouring
   mappings therefore always have at least two unmapped pages between their
   usable ranges.
3. **Ownership, not manual teardown.** `ioremap` returns an `IoMapping` that is
   not `Clone`. `Drop` unmaps the pages, flushes the TLB, and returns the span
   to the allocator. A driver stores the mapping next to its register base; a
   future detach drops it.
4. **Device unmap never frees frames.** `paging::unmap_pages` returns leaf
   frames to the RAM allocator, which is right for stacks and wrong for a BAR.
   `paging::unmap_device_pages` clears the PTEs and flushes without touching the
   frame bitmap.
5. **Allocation-free allocator.** `IoSpace<N>` is a fixed table of free ranges
   (first fit, coalescing on release). The kernel instantiates it with 64 slots,
   which is enough for firmware-described devices and works before the heap.

## Consequences

- An out-of-bounds register access faults at the device boundary. The qtest
  self-test maps a RAM frame and asserts that both guard pages have no
  translation.
- `ioremap` can fail (window exhausted or table full). Callers already had to
  handle a failed map; they now also have to keep the `IoMapping` alive, which
  is enforced by the borrow checker because the register accessors take a raw
  address from the mapping.
- Page-table frames for an emptied 2 MiB region are retained, not reclaimed.
  They stay inside the MMIO window and are reused by the next mapping.
- `Driver` has no `detach` method yet. The unmapping mechanism exists, but no
  hot-unplug path calls it; the mapping drops when its owning driver state does.
