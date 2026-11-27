# ADR 0017: Submission/completion ring design

- Status: accepted (Phase 8.2)
- Date: 2026-11-28

## Context

Phase 8.1 gives processes channels, signals, futexes, and shared VMOs. A
syscall per operation is correct but has a high fixed cost. The ring moves the
producer/consumer bookkeeping into shared memory and amortises entry cost over a
batch, while keeping the kernel's validation rules unchanged.

## Decision

1. **One VMO per ring.** The first page is a header, followed by the SQ and CQ,
   each page-aligned. Userland and the kernel access the same physical frames
   through their own mappings; no kernel-side copy of the ring is needed.
2. **Free-running 32-bit indices with acquire/release.** The producer writes a
   slot and publishes the tail with `Release`; the consumer loads the tail with
   `Acquire`, copies the slot, and publishes the head with `Release`. The CQ
   uses the symmetric protocol. Entries are power-of-two and masked.
3. **Fixed 64-byte SQE / 16-byte CQE.** Explicit little-endian codecs in
   `centaur-ring`. The kernel decodes from a private array, never from the live
   mapping.
4. **Synchronous execution first.** `ring_enter` executes the submitted batch
   on the caller. `min_complete` is validated against `to_submit`; the batch
   always completes before the syscall returns. The optional SQ-poll thread is
   deferred, and the ABI does not depend on it.
5. **Overflow is counted, not buffered.** A full CQ increments
   `cq_overflow` and drops the completion. `cq_tail` never advances past the
   ring, so no memory is corrupted and userland can detect loss.
6. **Registered buffers are pinned at VMA granularity.** Registration
   validates every page once and marks the range in the address space; `unmap`
   and `vmo_unmap` return `EBUSY` while a pin overlaps. Operations using a
   registered index skip the per-op range walk.
7. **A separate `ring_register` syscall.** Registration is setup, not a data
   path operation, so it does not consume SQEs.

## Consequences

- A ring maps a bounded amount of memory (under 1 MiB at the current limits)
  and uses contiguous VMO frames; a future scatter-gather VMO can relax the
  size bound.
- Because execution is synchronous, a blocking op (`TIMEOUT`, `FUTEX_WAIT`,
  `WAIT_SIGNAL`, a full channel) blocks the producer as well. This is
  acceptable for the first cut and visible in the benchmark.
- Registered-buffer pins live until the range is explicitly unpinned or the
  address space is destroyed. A future `ring_unregister` can release them when
  the ring object drops.
- The CQ overflow counter is the authoritative loss signal; a side buffer can
  be added later without changing the entry layout.
