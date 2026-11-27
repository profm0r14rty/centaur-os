# ADR-0008: No recursive mapping

* Status: accepted
* Date: 2026-11-27
* Phase: 3

## Context

A page-table walker needs to read and write page-table pages. Three common
techniques are:

1. **Recursive mapping**: one PML4 slot points back at the PML4, so the tables
   appear at a fixed virtual address and can be walked with ordinary pointers.
2. **Physical map**: the direct map (HHDM) converts a physical table frame to a
   virtual address.
3. **Identity window**: a reserved virtual range maps the page-table frames
   one-to-one.

Chiron already receives a higher-half direct map from Limine and uses it for
ACPI tables and physical memory. Recursive mapping reserves a top-level slot,
pollutes the TLB with self-referential translations, and has to be mirrored
carefully into every address space.

## Decision

Chiron uses the **physical map** technique:

* A page table is identified by its physical root frame (`CR3` value).
* Entries are read and written through the HHDM plus the physical frame.
* The HHDM is part of the shared kernel half of every address space.
* No PML4 slot points at the PML4 itself. There is no fixed self-map address.

`centaur-mm::paging::PageTable<A>` is generic over `FrameAccess`, which the
kernel implements using the frame allocator and the HHDM. Address spaces fork
the kernel by copying PML4 entries 256..511; the lower half is private.

## Consequences

* A physical frame is the only handle needed to walk a table; address-space
  creation copies upper-level entries instead of rebuilding a self-map.
* Every mapping change needs an explicit `invlpg` (or a full `CR3` reload when
  a large range changes). The kernel does this in `mm::paging`; the core crate
  is architecture-independent.
* The HHDM must cover the frames that hold page tables, which is true because
  they come from the physical frame allocator.
* A future SMP implementation needs TLB shootdown IPIs; with a recursive map it
  would still need them, so this is not a regression.
* The kernel image's HHDM alias must be made read-only to preserve W^X
  (ADR-0007).

## Alternatives considered

* **Recursive slot 511.** Rejected: fixed-slot pressure, TLB pollution, and a
  second way to reach memory that W^X and SMAP/SMEP reasoning must account for.
* **Identity-map all physical memory.** Rejected: an extra 1:1 virtual region
  with no benefit over the direct map Limine already supplies.
* **Walk tables through a temporary window.** Rejected: requires serialising
  every table access and remapping on each walk.
