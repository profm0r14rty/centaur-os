# ADR 0018: No-TOCTOU rule for submission entries

- Status: accepted (Phase 8.2)
- Date: 2026-11-28

## Context

Userland owns the ring mapping and can write it concurrently with a
`ring_enter`. If the kernel decoded an SQE in place, a hostile or buggy producer
could change the opcode, handle, pointer, or length between the validation of
one field and the use of another. That is a classic time-of-check to
time-of-use (TOCTOU) bug, and it is unacceptable on a path that reaches
capability tables and user memory.

## Decision

1. **Copy the whole SQE once.** The kernel copies 64 bytes from the SQ slot into
   a private `[u8; 64]` and decodes only that copy. All later validation and
   execution use the private value. A concurrent write can change the shared
   ring but cannot change the operation being executed.
2. **Validate every field before use.** Reserved bytes must be zero, the opcode
   must be known, the handle must resolve with the required right, the buffer
   range must be canonical and inside the user half, and the length must be at
   most 1 MiB. A failure produces a negative CQE and does not abort the batch.
3. **One path for handle resolution.** Ring opcodes use the same capability
   table and the same move/attenuate helpers as the synchronous syscalls. There
   is no ring-only shortcut that skips a right check.
4. **Registered buffers are validated once and pinned.** The descriptor array
   is copied into kernel memory once, every page is checked, and the range is
   pinned so it cannot be unmapped or remapped underneath the kernel. Using a
   registered index ignores the SQE's address and length, which must be zero.
5. **The CQ is bounded by construction.** A completion is written only when
   `cq_tail - cq_head < cq_entries`; otherwise the overflow counter advances.
   The kernel never writes through an out-of-range slot.
6. **No panic on malformed input.** Unknown opcodes, bad handles, bad pointers,
   huge lengths, and reserved-bit violations are ordinary error results. The
   malformed-SQE corpus in the kernel self-test asserts this.

## Consequences

- The private copy is 64 bytes per SQE; a 4096-entry batch costs 256 KiB of
  temporary stack/heap space only if it is held for the whole batch. The
  implementation copies and executes one entry at a time, so the live scratch
  is one SQE.
- The buffer-length bound bounds the worst-case time spent in one operation and
  therefore the time a producer is stalled.
- Pinning is VMA-granularity, not physical-frame-granularity. That is enough to
  stop unmap/remap, while keeping the implementation small.
- A future asynchronous worker must preserve the same copy-once rule; the SQE
  must never be re-read from the shared ring after validation.
