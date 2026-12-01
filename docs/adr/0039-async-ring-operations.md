# ADR 0039: Kernel-owned pending ring operations

- Status: accepted (MG R7.2 implements it; see the implementation notes at the end)
- Date: 2026-12-01
- Supersedes: ADR-0017 §4 (synchronous `ring_enter`) and ADR-0020 (a task's
  blocking operations serialise when they share a ring)
- Builds on: ADR-0017 (layout and index protocol), ADR-0018 (no TOCTOU),
  ADR-0036 (scoped grants), ADR-0037 (revocable capabilities)

Design document: [async rings v2](../design/async-rings-v2.md).

## Context

`ring_enter` executes every submitted SQE on the calling thread. That was the
correct first cut: it kept the ABI identical to a syscall, needed no worker
context, and made the wait-queue plumbing optional. It also means a `TIMEOUT`,
an empty `CHANNEL_RECV`, or a `SOCKET_ACCEPT` blocks the producer and every SQE
behind it, one ring cannot run two blocking operations concurrently (ADR-0020
documents the `spawn_thread` workaround), and there is no way to express
dependencies between operations.

The measured cost shows the same problem from the other side. On the reference
qtest run a synchronous `nop` syscall was 787 cycles while ring NOP batches of
1, 32, and 128 were 4166, 1882, and 1589 cycles per operation: the ring pays a
syscall *and* performs the operation inline, so cheap operations are dominated
by the work they were supposed to amortise.

The gap is not in the codec. It is that an operation cannot outlive the syscall
that submitted it.

## Decision

1. **`ring_enter` admits, it does not execute.** It copies each SQE once into
   private memory, validates it, resolves its capability, pre-faults and pins
   its user buffer, charges a pending slot, and starts the operation. Nothing
   slow runs on the submitter's stack.
2. **An operation that can block becomes a kernel-owned pending operation.** It
   has a generation-tagged token, an atomic state
   (`Pending | Waiting | Running | Completed | Freed`), a resolved
   `KernelObject`, its decoded arguments, an optional pinned user range, an
   optional link chain, and an optional deadline. Operations live in a
   per-ring slot table with a global budget; exhaustion is `-EAGAIN`, not a
   dropped submission.
3. **Three execution classes.** Inline (completed during admission), Waiting
   (registered on an object's wait list and completed by whoever changes it),
   and Worker (runs on one of two fixed kernel worker threads when the work may
   sleep or take a sleeping lock). A completion that moves data into or out of
   user memory is finalised by the submitter or a worker, never by an interrupt.
4. **Completions are posted through one bounded stash.** Any context — submitter,
   worker, timer interrupt, network service thread — pushes a 16-byte completion
   record under one interrupt-safe spinlock; a single drainer appends to the CQ
   in FIFO order. The CQ stays single-writer, the acquire/release protocol and
   the `cq_overflow` counter are unchanged, and nothing is written outside the
   ring.
5. **`ring_wait` is a blocking wait on the CQ tail** with a deadline and no
   polling. `ring_enter`'s `min_complete` becomes "wait after admission", which
   is what callers already asked for.
6. **An optional SQ-poll thread may own the SQ**, gated by a
   `KIND_RINGPOLL` manifest grant. Exactly one context consumes the SQ at any
   time: with SQ-poll active, `ring_enter(to_submit != 0)` is `EINVAL`, and the
   poll thread is the consumer. It spins, then yields, then sleeps after an idle
   timeout, and is woken by a doorbell.
7. **Linked SQEs** (`SQE_F_LINK`) start one at a time; a failed member completes
   the rest with `-ECANCELED` without executing them. `LINK_TIMEOUT` arms a
   deadline for the rest of the chain; expiry fails the chain with `-ETIME`.
   Followers are retained as private SQE snapshots, so deferred admission never
   re-reads shared memory.
8. **`CANCEL`** matches pending operations on the calling ring by `user_data`,
   is always inline, and is best effort: an operation already inside a device
   request reports `-EALREADY` and the request is discarded. The atomic state
   machine guarantees exactly one completion per operation under any race.
9. **Fixed buffers and fixed files are registration tables on the ring.** Buffers
   are pinned at VMA granularity (as today) and files are resolved once with
   their rights captured; every operation still checks the right it needs.
   Pins are refcounted, and `mprotect` now returns `EBUSY` on a pinned page
   because workers copy through the direct map.
10. **Fairness is part of the contract.** The worker pool round-robins across
    rings with a per-ring burst, the pending budget is global with a per-ring
    cap, poll threads are ordinary normal-class threads that yield, and
    `ring_wait` drains at most one CQ per call.

## Consequences

- An operation can now outlive its submitter's syscall, its capability handle,
  and its process. That is only sound because a pending operation holds
  `Arc<RingShared>` (so the CQ, stash, and slot table stay alive), holds
  `Arc<Process>` (so the address space and the pinned pages stay alive), and
  holds its resolved `KernelObject` (so dropping the handle cannot pull the
  object away mid-operation).
- `Process::drop` must cancel and wait for every pending operation of every ring
  before it tears down the address space. This is a new ordering rule, and the
  one thing a future change must not break.
- A ring destroyed with operations in flight is a supported, tested state:
  cancellation completes everything with `-ECANCELED` into a stash nobody reads,
  and the VMO is freed when the last operation drops its reference.
- `cq_overflow` becomes a pathological-case watchdog rather than the normal loss
  signal: asynchronous completions are bounded by the pending cap and the stash
  is sized to match, so a well-behaved producer loses nothing; a producer that
  never drains still gets a counted, non-corrupting failure.
- Completion of a data-bearing operation may happen on a kernel worker, which
  means user memory is reached through the owning address space (pin plus
  translate plus direct map) instead of the current thread's CR3. `usercopy`
  gains an address-space variant and the exception-table path stays for
  submitters.
- Wait lists gain an async waiter kind (`Waiter::{Thread, Op}`), so every wake
  site can complete an operation without a blocked thread. This touches
  `centaur-lock`, and four kernel modules that use the queue state directly
  switch to the `sync::WaitQueue` wrapper.
- Timer deadlines gain an action (`TimerAction::{WakeThread, CompleteOp}`), so a
  `TIMEOUT` is a wheel entry instead of a sleeping thread. 10 000 concurrent
  timers become affordable.
- Every SQ-poll thread that exits leaks its 32 KiB kernel stack, because
  `sched::reap` retains stacks. Live SQ-poll rings are therefore capped at 8.
- The ABI moves to 14. The ring wire format is compatible: two opcodes, two
  header words, previously-forbidden flag bits, one extra `ring_setup`
  argument, one extra `ring_register` argument, and one new syscall.
- Costs that the design accepts and R7.4 must measure rather than claim: batch-1
  ring operations are slower than a syscall, a single latency-bound read is
  cheaper as a syscall, and a workload whose operations all complete inline pays
  shared-memory bookkeeping for nothing.

## Alternatives rejected

- **One thread per blocking operation.** It is what ADR-0020 already asks
  userland to do. A 32 KiB stack and a scheduler entry per operation is the cost
  R7 exists to remove, and 10 000 concurrent operations cease to be possible.
- **A multi-producer CQ with a CAS-published tail and reservation counter.** It
  removes the stash lock but adds out-of-order publication, racy overflow
  accounting, and a loom model for a path that is not the bottleneck. A single
  serialised poster is cheaper and easier to prove.
- **Polling workers for timers, signals, and futexes.** Turns latency into a
  function of the poll interval and burns a CPU proportional to the number of
  waiters.
- **Copying an SQE only when its operation starts.** Cheaper at admission, but
  it lets a producer change an operation after `sq_head` advanced, which is the
  TOCTOU that ADR-0018 forbids.
- **A userland-only reactor over a synchronous ring.** Keeps ADR-0017 intact but
  cannot provide cancellation, linking, or more than one concurrent blocking
  operation per ring, and does not move the measured cost.

## Implementation notes (R7.2)

The kernel implementation keeps every decision above and differs from the design
document in five places, each for a reason that showed up in code:

1. **Wait lists are sibling lists, not a new waiter kind.** Every object that can
   complete an operation keeps an `OpWaiters` list of operation tokens next to its
   thread wait queue, and each existing wake site calls both. Adding a `Waiter`
   variant to `centaur-lock::WaitQueueState` would have changed every queue user
   in the kernel; two lists per object is smaller and cannot silently drop a
   wakeup because a call site was missed.
2. **Op deadlines use a `TimerWheel` owned by the ring module** rather than a
   `TimerAction` variant in `centaur-sched`. The timer interrupt only decides that
   a deadline expired and queues the token; a thread context performs the
   completion, so no completion path runs in interrupt context at all.
3. **Cancellation succeeds for `Pending` and `Waiting` operations only.** A
   running operation returns `-EALREADY`; there is no in-band cancellation point.
   That is simpler than the design's best-effort request and still satisfies
   "exactly one completion per operation".
4. **Pending operations are held in one global token map** (`BTreeMap<u64,
   Arc<PendingOp>>`) instead of a per-ring generation-tagged slot table. Tokens
   are never reused, so there is no ABA; the cost is one global lock and an
   `O(log n)` lookup per wakeup. The slot table remains the target if R7.4 shows
   contention.
5. **A chain belongs to the process that submitted it** (`Arc<Process>` captured
   at admission) and followers are admitted from the worker queue. The design's
   process-id lookup would have made a self-test without a registered process
   impossible and added a registry lock to every chain step.
