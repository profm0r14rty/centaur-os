# ADR 0019: userland size-class heap

## Context

Userland is `no_std` and needs `alloc` for strings, vectors, tables, and the
async executor. The kernel exposes VMOs and `vmo_map` but no heap. A general
allocator has to be small, auditable, and testable without booting.

## Decision

`centaur-alloc` implements size classes over page-backed slabs:

- eight power-of-two classes from 16 bytes to 2 KiB, each slab one 4 KiB page;
- free slots are intrusive singly-linked lists; freeing returns the slot to its
  class and never unmaps the page;
- allocations larger than 2 KiB get a contiguous page run with a header holding
  the page count and alignment offset;
- a `PageSource` trait supplies pages. Userland implements it with
  `vmo_create` + `vmo_map` at the next address in a fixed 64 MiB arena; host
  tests use a preallocated, page-aligned arena.

The allocator is behind a small spin lock because `GlobalAlloc` takes `&self`.
Host tests cover alignment, reuse, large allocations, exhaustion, and a
proptest that allocates/frees randomly and checks payload integrity.

## Consequences

- No page is returned to the OS in v1. Long-lived processes that allocate and
  free very large buffers can exhaust the arena; the async runtime avoids this
  by streaming executables into VMOs in 8 KiB chunks instead of reading them
  into the heap.
- Slab slack is bounded by the largest class per page and is acceptable for a
  small userland.
- The `PageSource` boundary keeps the allocator host-testable and makes a later
  `unmap`-on-release implementation a local change.
