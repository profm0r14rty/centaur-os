# ADR-0034: Per-address-space CPU masks for targeted TLB shootdown

- Status: accepted
- Date: 2026-12-01

## Context

User threads may run on any CPU, but TLB shootdown was broadcast to every online
CPU. Broadcasting is correct but pays a full flush on unrelated CPUs, and there
was no record of which CPUs actually have a given `CR3` loaded. The old global
`CURRENT` address-space slot also assumed one CPU.

## Decision

- `AddressSpace` owns an `AtomicU64` mask of CPUs that may have its root in
  `CR3`.
- The scheduler attaches the incoming space **before** the `CR3` write and
  detaches the outgoing space **after** it. Without PCID, the `CR3` write
  invalidates the old non-global entries, closing the race.
- `tlb::flush_mask(mask)` flushes the local CPU and sends NMI/acknowledgement
  only to CPUs in the mask. Kernel mappings continue to use `flush_all`.
- Address-space page-table/VMA/accounting state lives behind one lock; the PML4
  root is immutable. A real user fault resolves the running thread's process
  address space; the global `CURRENT` is test-only.
- Process main threads stay on their spawning CPU for now; threads created by
  `thread_create` default to the online set and may run anywhere.

## Consequences

TLB shootdown cost follows the number of CPUs that actually map the space.
PCID is deliberately deferred; enabling it later requires `INVPCID` on detach.
Holding the address-space lock across the shootdown is safe because the NMI
handler takes no address-space lock.

## Alternatives rejected

- Broadcast every user unmap.
- A global address-space lock.
- PCID/INVPCID in this phase.
- Per-thread address-space copies.
