# ADR 0016: Channels, futexes, and VMO-backed shared memory

- Status: accepted (Phase 8.1)
- Date: 2026-11-28

## Context

Phase 8 needs inter-process messaging, a wait primitive for userland locks, and
shared memory. The primitives must fit the capability model: no raw object ids,
rights can only decrease, and a transferred handle must not remain valid in the
sender. The kernel is single-CPU today but the design should not encode that as
a correctness assumption.

## Decision

1. **One channel object, two endpoint capabilities.** A channel owns two
   independent bounded FIFOs (16 messages each, 4 KiB payload, eight handles).
   A `ChannelEnd` is an `Arc` shared by every handle to that side; when the last
   handle drops, `Drop` marks the side closed and wakes both endpoints.
2. **Handles move, they do not copy.** `channel_send` validates every source
   handle (including `TRANSFER`), waits for queue space, re-validates, removes
   the handles, and enqueues while interrupts are disabled. The receiver inserts
   the objects with `old_rights & requested_rights`.
3. **Blocking uses queue-plus-condvar, not polling.** Each endpoint has a wait
   queue. The predicate check, waiter insertion, and block happen with
   interrupts disabled, which closes the lost-wakeup window on a single CPU.
4. **Futex keys are physical.** `wait_on` reads the user word, then translates
   it and keys the bucket by the physical byte address. Shared VMO mappings at
   different virtual addresses coalesce; private anonymous pages do not.
   Waiters are FIFO and `wake(n)` drains the oldest `n`.
5. **VMOs are contiguous frames.** `vmo_create` allocates a physically
   contiguous zeroed run (max 16 MiB) and maps it with `VmaKind::Physical`.
   `vmo_unmap` only accepts pages backed by the same VMO. The VMO owns the
   frames and frees them on the last `Arc` drop.
6. **Signals are manual-reset.** `signal_set` wakes everyone and leaves the flag
   set; userland clears it explicitly. This avoids the lost-wakeup and
   thundering-herd trade-offs of auto-reset semantics for a first primitive.

## Consequences

- A blocked send or receive can be woken by close, so peer-closure is
  observable and `EPIPE`/EOF are distinct outcomes.
- The physical futex key requires the page to be present; `wait_on` faults the
  page in through the normal usercopy path before translating it.
- Contiguous VMO allocation is simple to map and free but can fail on a
  fragmented machine; a future scatter-gather VMO can relax the 16 MiB bound
  without changing the syscall ABI.
- Channels are reliable and ordered but not zero-copy: the kernel copies the
  payload once into kernel memory. The ring design in ADR 0017 reuses the same
  message and handle-transfer rules.
