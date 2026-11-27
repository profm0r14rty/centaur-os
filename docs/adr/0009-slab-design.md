# ADR-0009: Slab allocator design

* Status: accepted
* Date: 2026-11-27
* Phase: 3

## Context

The kernel needs a `GlobalAlloc` before it can use `Box`, `Vec`, `Arc`, or a
`BTreeMap`. Most kernel objects are small (tens to a few hundred bytes), but
page tables, buffers, and user copies also need page-granular allocations. The
allocator must be simple enough to audit, must not allocate in order to
allocate, and must grow on demand from the frame allocator.

## Decision

The core lives in `centaur-mm::heap` and is generic over a `HeapBackend` that
maps zeroed pages and performs raw reads/writes.

* **Eight slab classes**: 16, 32, 64, 128, 256, 512, 1024, 2048 bytes.
* **One slab page per class page**: a 48-byte header (`magic`, class, block
  size, block count, next slab) followed by equal-sized blocks.
* **Intrusive free list at the end of each block.** The link occupies the last
  eight bytes of a free block, so the first bytes can stay poisoned with `0xCC`.
  A global per-class free list links blocks across slab pages.
* **Large objects** (larger than a class, or alignment above 16) get page runs.
  A 64-byte header at the first page stores `magic`, page count, base, user
  offset, and requested size. A back-pointer immediately before the returned
  address finds the header on free.
* **Growth, not shrinking.** A slab page is mapped when a class's free list is
  empty and is never returned. Large runs are unmapped on free and the kernel
  backend's bitmap reuses their virtual pages.
* **Debug instrumentation**: fresh blocks `0xAA`, freed blocks `0xCC`, an
  8-byte `0xA5` red zone after the requested bytes, allocation/free/leak
  counters, and a corruption counter. The checks are compiled out when
  `debug_assertions` is off.

The kernel backend reserves 1 GiB of virtual address space and keeps a 32 KiB
bitmap of 4 KiB pages for first-fit run allocation, so large allocations get
consecutive virtual pages without a second heap.

## Consequences

* Small allocations cost one free-list pop; there is no per-allocation metadata
  beyond the red zone in debug builds.
* Internal fragmentation is bounded by the next class (up to ~2x for tiny
  objects). The 48-byte header is 1.2% of a page.
* A slab page can never be freed; a future shrink policy needs a per-class
  reference count and an epoch/quiescence rule.
* Large allocations round to pages and pay a 64-byte header, but their virtual
  pages are reused.
* `alloc_error_handler` can read the accounting and panic with live/peak/slab
  counts because the counters are plain `u64`s, not allocations themselves.
* The heap cannot be used before `mm::heap::init`; the VMA tree and all `alloc`
  types are constructed after it.

## Alternatives considered

* **Buddy allocator only.** Rejected: 4 KiB minimum wastes most of a page on a
  32-byte object, and splitting/merging is more complex than eight free lists.
* **`dlmalloc` or a ported allocator.** Rejected: large unaudited surface and
  non-trivial `no_std` configuration; the phase values reviewability.
* **Per-CPU magazine caches.** Deferred: single CPU in Phase 3, and the lock is
  already an IRQ-safe spin lock. A future SMP phase can add magazines.
* **Unmap large objects immediately without virtual reuse.** Rejected: a 10 s
  stress exhausted the 1 GiB window even though live bytes stayed below 400 KiB.
