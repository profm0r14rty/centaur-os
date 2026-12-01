# ADR 0020: ring-driven async runtime

- Status: accepted (Phase 9); the timer-wheel and serialisation notes are
  superseded by the R7.3 update at the end

## Context

Phase 8 gave userland a submission/completion ring and `wait_many`. Phase 9
needs `block_on`, `spawn`, `sleep`, async reads/writes, and channel
send/receive. The kernel executes ring operations synchronously inside
`ring_enter`, so a task that sleeps blocks the calling thread.

## Decision

Split the runtime into two layers.

1. `centaur-async` is pure and host-testable. It defines `Op`, a `Reactor`
   trait (`submit`, `poll`, `wait`), an executor with a waker-backed ready
   queue, `block_on`, `spawn`, and futures for every ring operation. A mock
   reactor in the tests schedules completions deterministically and proves
   timer ordering, concurrent reads, channel round trips, and wakeup
   accounting.
2. `centaurlib::rt` binds the executor to the ring. `Runtime::block_on` drives
   one thread. `Runtime::spawn_thread` gives a task its own kernel thread and
   its own ring, so blocking ring operations such as `OP_TIMEOUT` genuinely
   overlap.

`OpFuture` submits on its first poll and becomes ready when the reactor has a
completion for its token. The executor wakes every task after a reactor
wakeup; over-waking is harmless and keeps the bookkeeping small.

## Update (R7.3)

The ring became truly asynchronous in R7.2 (ADR-0039), so two statements above no
longer hold:

- *"The executor has no timer wheel of its own: timers are ring operations."*
  The executor now owns a deadline queue. `Runtime::sleep` arms a timer and the
  executor blocks until the earliest deadline or a completion, whichever comes
  first; a sleep submits no ring operation. The ring's `TIMEOUT` opcode remains
  for kernel-side deadlines and for callers that only have a reactor.
- *"Cooperative tasks on one executor share a ring and serialize their blocking
  operations."* A blocking operation becomes a pending operation owned by the
  kernel, so tasks on one ring overlap. `spawn_thread` is now about CPU
  parallelism, not about avoiding a stalled ring.

`OpFuture` also cancels its operation when it is dropped before completion
(`Reactor::cancel`), so an abandoned future releases its buffer and its slot.

## Consequences

- Concurrency is real for thread-backed tasks (the boot demo's three timers
  finish in about the longest timer, not the sum).
- Cooperative tasks on one executor share a ring and serialize their blocking
  operations. This is documented rather than hidden.
- The executor has no timer wheel of its own: timers are ring operations, so
  host tests model exactly the operations userland submits.
- A future must not capture a reactor from another thread. `spawn_thread`
  builds the future inside the target thread, which enforces this by
  construction.
