# ADR 0028: Hoofprint fixed-record overwrite rings

## Status

Accepted.

## Context

Chiron needs tracing that is always safe to call, including from the scheduler,
interrupt handlers, page-fault path, allocator, and panic path. An allocating or
blocking tracer cannot be used in those contexts, and a reliable queue would
need a lock or a producer wait that can deadlock. The diagnostics that matter
most are the events immediately before a panic, which are exactly the events
most likely to be produced under a compromised allocator or lock state.

## Decision

- Every event is exactly 32 bytes: TSC, sequence, CPU, id, three arguments,
  and four reserved bytes.
- Each CPU owns a private overwrite ring of 1024 records. A writer is one
  `fetch_add` on the per-CPU sequence counter followed by volatile field stores.
  There is no lock, allocation, or formatting on the recording path.
- The final store is the sequence; a reader accepts a record only if the
  sequence still matches after an acquire fence. A reader that catches a
  writer or an overwrite skips the record. Losing one event is acceptable for a
  flight recorder; blocking a CPU is not.
- Event ids are compile-time constants. Names live in a linker-preserved
  `.hoofprint` section, so the kernel can enumerate them without a runtime
  registry.
- The disabled path is one relaxed load and one predictable branch. The
  `qtest-bench` kernel probe measures both paths on every benchmark run.

## Consequences

- Reads are best-effort and may miss the newest record while it is being
  written.
- Sequence numbers are 32-bit in the record; a reader also checks the full
  64-bit slot sequence, so wrap only affects a record written exactly at the
  32-bit boundary.
- Every CPU costs 32 KiB of BSS for its ring. The kernel supports at most eight
  CPUs, so the total is bounded at 256 KiB.
- Event argument fields are 32 bits. Events that need a full 64-bit value split
  it across two arguments.

## Alternatives considered

- **A global locked ring**: serialises every CPU and is unusable in an
  interrupt or panic. Rejected.
- **A reliable per-CPU queue with producer backpressure**: can stall the
  scheduler under load. Rejected for the flight recorder.
- **A dynamically sized trace buffer**: requires allocation in the hot path.
  Rejected.
