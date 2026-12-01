# Asynchronous ring operations (ring v2) — design

- Status: **implemented** (MG R7.2); the deviations from this design are listed
  in [Implementation notes](#implementation-notes-r72) and in ADR-0039
- Phase: R7 (truly asynchronous rings)
- Date: 2026-12-01
- Supersedes the execution model of [ADR-0017](../adr/0017-async-ring-design.md)
  §4 (`ring_enter` executes synchronously) and
  [ADR-0020](../adr/0020-ring-async-runtime.md) (cooperative tasks serialise
  blocking operations). The wire layout, the acquire/release protocol, and the
  no-TOCTOU rule of [ADR-0018](../adr/0018-sqe-no-toctou.md) are kept and
  extended.
- Decision record: [ADR-0039](../adr/0039-async-ring-operations.md)

Scope of this micro-goal: **design only**. No code, no ABI constant, no kernel
change. R7.2 implements it; R7.3 rebuilds the userland reactor on it; R7.4
measures it. Nothing in this document is measured yet, and none of it may be
described as working until R7.2's qtests produce the markers listed in
[Tests](#tests).

## Problem

The ring of ADR-0017 is shared memory around a syscall, not an asynchronous
interface. Four concrete failures:

1. **A blocking op stalls the whole batch.** `ring_enter` executes each SQE on
   the submitting thread. A `TIMEOUT` of 100 ms, a `CHANNEL_RECV` on an empty
   channel, or a `SOCKET_ACCEPT` with no connection blocks the producer and
   every SQE behind it. The batch cannot overlap anything.
2. **One ring has no concurrency.** ADR-0020 documents the consequence: two
   futures on one executor "serialise their blocking operations". The only
   escape is `spawn_thread`, which costs a kernel thread and a private ring per
   concurrent operation.
3. **There is no way to express dependencies.** The old malformed-SQE corpus in
   `kernel/src/ring.rs` has no notion of an SQE that must run after another, so
   a request/response pair becomes two syscalls and two round trips.
4. **The measured cost is a loss.** On the reference TCG qtest run the
   synchronous `nop` syscall was 787 cycles and ring NOP batches of 1, 32, and
   128 were 4166, 1882, and 1589 cycles per operation
   (`docs/src/ipc.md`). The ring pays a syscall *and* shared-memory bookkeeping,
   so at batch 1 it is 5.3x a syscall and at batch 32 it is still 2.4x. R7.4's
   goal is under half a syscall per operation at batch >= 32; that cannot be
   reached while each SQE also performs its operation inline.

The missing piece is not a faster codec. It is that **an operation must outlive
the syscall that submitted it**, without a thread per operation.

## Goals

1. `ring_enter` *admits* work and returns. Admission cost per SQE is a copy, a
   decode, a handful of atomics and a capability check — never a device
   transfer, a page-cache fill, or a sleep.
2. An operation that would block becomes a kernel-owned **pending operation**
   with a stable identity, a completion machine, and a release path that runs
   without userland cooperation.
3. Completions are produced by whatever actually finishes the work: a device
   interrupt, the network service thread, the timer interrupt, or a worker
   thread. They are appended to the CQ by exactly one serialised poster.
4. A blocking kernel-side wait primitive for the CQ tail (`ring_wait`), with a
   deadline, and without a 1 ms poll loop.
5. An optional per-ring SQ-poll thread, gated by a manifest grant, with an idle
   timeout and a documented doorbell.
6. Linked SQEs (`SQE_F_LINK`) with an explicit per-chain deadline opcode
   (`LINK_TIMEOUT`), and a `CANCEL` op with defined race semantics.
7. Fixed (registered) buffers and fixed (registered) files, so a hot loop does
   not pay a page walk or a handle-table lookup per operation.
8. Fairness between rings that share the worker pool, the poll threads, and the
   global pending budget.
9. Every property of ADR-0017 and ADR-0018 that still applies is preserved:
   one private copy per SQE, no kernel write outside the ring, CQ overflow
   counted and never corrupting, registered buffers pinned.

## Non-goals

- Multishot operations, buffer-provided receive, splice/sendfile, and
  scatter-gather buffers. The SQE has room for them; R7 does not ship them.
- Replacing the scheduler's thread-blocking primitives. Threads still block the
  way they do today; async operations are an additional execution path.
- A second network stack or a second block layer. Workers call the same
  `centaur-vfs`, `centaur-block`, and `centaur-net` APIs the syscalls call.
- Zero-copy I/O. Buffers are pinned, not remapped into the kernel.
- Changing `wait_many`. R7.3 makes userland stop needing it; the syscall stays.
- Real-time guarantees. Fairness here means "no ring starves", not "bounded
  latency".

## Model

```
                     admission                     execution
 user thread                    kernel shared state               completion
 ───────────                    ───────────────────               ──────────
 ring_enter ──┐                 ┌──────────────────┐
   copy SQE   │   validate ────►│ pending slot     │
   publish    ├──► pre-fault    │  state: Pending  │──► inline     ─┐
   sq_head    │    pin buffer   └────────┬─────────┘                │
              │                          │                          │
              │             ┌────────────┼────────────┐             │
              │             ▼            ▼            ▼             │
              │        wait queue     worker      timer IRQ         │
              │        (object)       pool        (wheel)           │
              │             │            │            │             │
              │             └────────────┴────────────┘             │
              │                          │                          ▼
              │                          └────────────────► completion stash
              │                                                   │
              │   ◄──── ring_wait / ring_enter drain ◄───────────┘
              │                                                   │
              └──────────────────────── CQ (single poster) ───────┘
```

Three execution classes, decided per operation at admission:

| Class | Meaning | Examples |
| --- | --- | --- |
| `Inline` | The operation is attempted on the submitter during admission and completes before `ring_enter` returns. | `NOP`, page-cache-hit `READ`, `FUTEX_WAIT` whose word already differs, `SIGNAL` already set, `CANCEL`, `LINK_TIMEOUT` |
| `Waiting` | The operation is registered on an object's wait list (and optionally the timer wheel) and completed by whoever changes that object's state. No thread is blocked on its behalf. | `TIMEOUT`, `FUTEX_WAIT`, `WAIT_SIGNAL`, empty `CHANNEL_RECV`, `SOCKET_ACCEPT` |
| `Worker` | The operation needs a context that may sleep or take a sleeping lock, so a kernel worker thread runs it and should not be blocked on the submitter's stack. | `READ`/`WRITE` page-cache miss and block I/O, socket retry after a wakeup, full `CHANNEL_SEND` |

The rule that decides between `Waiting` and `Worker` is ownership of the final
copy:

> **A completion that carries data into (or out of) user memory is finalised by
> the submitter or by a worker, never by an interrupt or by the network service
> thread. A completion that carries only a result code may be posted from any
> context.**

This keeps interrupt handlers to one atomic push and one wakeup, and it keeps
the single network-stack thread from doing another process's 4 KiB copy.

## Kernel objects

The current `kernel/src/ring.rs` `Ring` is one struct with everything in it.
R7 splits it so the destruction order is expressible:

```rust
/// Everything a pending operation needs to stay alive.
struct RingShared {
    vmo: Arc<Vmo>,
    base: PhysAddr,
    layout: RingLayout,
    stash: IrqSpinLock<CompletionStash>,   // bounded FIFO of undelivered CQEs
    cq_waiters: WaitQueue,                 // ring_wait sleepers
    slots: IrqSpinLock<SlotTable>,          // pending slots + free list
    pending: AtomicU32,                     // in-flight operations
    completed: AtomicU64,                   // diagnostics
}

/// The capability object in the handle table.
struct Ring {
    shared: Arc<RingShared>,
    buffers: IrqSpinLock<Vec<RegisteredBuffer>>,
    files: IrqSpinLock<Vec<RegisteredFile>>,
    poll: AtomicU8,                         // Off | Starting | Running | Stopping
    flags: u32,
    owner_pid: u64,
}
```

`KernelObject::Ring(Arc<Ring>)` is unchanged in kind. Pending operations hold
`Arc<RingShared>` and `Arc<Process>`, never `Arc<Ring>`:

- `Arc<Process>` keeps the address space, and therefore the pinned user pages,
  alive until the last operation touching them finishes. Today `PROCESSES`
  holds the only `Arc<Process>`; a raw `*mut Process` captured by a worker would
  dangle after `Process::drop` ran `address_space.teardown()`.
- `Arc<RingShared>` (not `Arc<Ring>`) breaks the ownership cycle
  `Ring -> slots -> op -> Ring`, and still guarantees that the CQ, the stash,
  and the slot table outlive the last in-flight operation.
- `Ring`'s registrations (`buffers`, `files`) are *not* reachable from a pending
  operation. A pending `READ` that used `buf_index = 3` resolved the buffer's
  address and length at admission and pinned it; unregistering afterwards
  cannot pull the memory out from under the operation.

```rust
struct PendingOp {
    state: AtomicU8,          // Pending | Running | Waiting | Completed | Freed
    opcode: u8,
    user_data: u64,
    process: Arc<Process>,
    object: Option<KernelObject>,   // resolved at admission, with rights
    rights: Rights,
    user: Option<UserRange>,        // pinned range + cached first page
    args: OpArgs,                   // decoded, never re-read from the SQ
    chain: Option<Arc<LinkChain>>,  // Some when this op is a link member
    deadline: Option<u64>,          // absolute ns, for TIMEOUT / LINK_TIMEOUT
    next_free: u32,
    generation: u32,
}
```

Slot identity is `(index: u32, generation: u32)` packed into a `u64` **op
token**. The generation increments on every reuse, so a stale token in a timer
wheel, a wait list, or a `CANCEL` frees nothing. This is the same anti-ABA
argument as the capability handle table, applied to operations.

### Operation state machine

```
            admission            worker/timer/wakeup
   (new) ──────────────► Pending ──────────────────► Running
                           │  ▲                        │
                     cancel│  │re-arm (wait again)     │ complete
                           ▼  │                        ▼
                        Cancelled ──────┐        Completed
                                        ▼            │
                            (post CQE, unpin,        │ post CQE, unpin
                             free slot)              ▼
                                                   Freed
```

Every transition is a `compare_exchange` on `state`. Exactly one context wins
each transition, and **only the winner of `* -> Completed` posts a completion**.
Cancellation therefore cannot double-post, and a completion that races a
cancellation yields exactly one CQE whose result is either `-ECANCELED` or the
real result, never both. This is host-testable in `centaur-ring` and
loom-checkable; it is the single most important invariant in R7.

## ABI changes (ABI 14)

All numbers below are proposals; the names are the contract.

### Ring header (first 64 bytes of the mapping)

| Offset | Field | Change |
| --- | --- | --- |
| 0 | `sq_head` | unchanged |
| 4 | `sq_tail` | unchanged |
| 8 | `cq_head` | unchanged |
| 12 | `cq_tail` | unchanged |
| 16 | `sq_dropped` | unchanged |
| 24 | `cq_overflow` | unchanged (authoritative loss signal) |
| 32 | `flags` | bit 0 `RING_HDR_SQPOLL` set while a poll thread owns the SQ |
| 36 | `pending` | **new** (was `reserved`, always zero) |
| 40 | `completed` | **new** diagnostics counter |
| 48 | `reserved` | must be zero |

`pending` is read-only for userland and lets a runtime size its `ring_wait`
correctly: the maximum number of completions it can still expect is
`pending + (cq_tail - cq_head)`. Repurposing offset 36 is safe: ADR-0017
documented it as reserved and the kernel has always written zero.

### `ring_setup`

```
ring_setup(sq_entries, cq_entries, flags, out, pending_cap) -> 0 | -errno
```

- `flags` bit 0 = `RING_SETUP_SQPOLL`; every other bit must be zero.
- `pending_cap` is the maximum number of concurrently pending operations this
  ring may own. `0` selects the default of 256. The kernel rounds *up* to a
  power of two, clamps to 16384, and charges it against the global budget
  (`MAX_PENDING_OPS = 16384`). A request that cannot be charged returns
  `ENOMEM`. The slot table is allocated once, at setup.
- `out` is the existing `RingSetup` record; its `flags` field becomes an
  **output feature mask** (`RING_FEATURE_LINK`, `RING_FEATURE_CANCEL`,
  `RING_FEATURE_FIXED_FILES`, `RING_FEATURE_SQPOLL`, `RING_FEATURE_WAIT`) so a
  userland library can detect support instead of probing with `EINVAL`.
- `RING_SETUP_SQPOLL` requires a `KIND_RINGPOLL` capability in the caller's
  table, which the spawn path installs only when the manifest grant allows it
  (see [SQ-poll thread](#sq-poll-thread)).

### `ring_enter`

```
ring_enter(handle, to_submit, min_complete, flags) -> submitted | -errno
```

- `flags` bit 0 = `RING_ENTER_WAKE`: poke the SQ-poll thread (a doorbell). With
  `to_submit == 0` and `min_complete == 0` this is a pure doorbell.
- `min_complete` is no longer capped at `to_submit`. After admission, if
  `min_complete > 0`, the call waits until at least that many CQEs are readable
  (or the ring is drained and nothing is pending), with no timeout. This is
  backward compatible: the R6 userland passed `0`, and the kernel self-test
  that passed `min_complete == to_submit` now gets exactly the waiting
  semantics it always wanted.
- While a poll thread owns the SQ, `to_submit != 0` returns `EINVAL` (see
  [Single SQ consumer](#single-sq-consumer)).

### `ring_wait`

```
ring_wait(handle, min_complete, timeout_ns, flags) -> completions_available | -errno
```

`min_complete` may be zero, which means "wait for any completion". Returns the
number of CQEs readable, which is at least `min_complete` on success, and
`-ETIME` on deadline expiry with fewer. `timeout_ns == 0` polls.
`flags` must be zero. The call drains the stash first, so a pending completion
never leaves a waiter asleep.

### `ring_register`

```
ring_register(handle, kind, items, count) -> 0 | -errno
```

| `kind` | `items` | Meaning |
| --- | --- | --- |
| 0 | `RingBuffer[]` | register pinned buffers (today's behaviour) |
| 1 | `u64 handle[]` | register fixed files |
| 2 | — | unregister buffers |
| 3 | — | unregister files |

`count == 0` with kind 0 or 1 is `EINVAL`; use kind 2 or 3. The old
`ring_register(handle, buffers, count)` maps to kind 0 and keeps its meaning, so
userland only needs the new argument.

### SQE flags

`flags` (offset 1) has always been required to be zero. It becomes:

| Bit | Name | Meaning |
| --- | --- | --- |
| 0 | `SQE_F_LINK` | the next SQE in the batch is a successor; do not start it until this one completes successfully |
| 7 | `SQE_F_FIXED_FILE` | `handle` is an index into the registered-file table, not a capability handle |

Every other bit is `EINVAL`. `SQE_F_LINK` and `SQE_F_FIXED_FILE` may combine.
`handle_count` stays where it is (offset 6); ADR-0017's prose about "flags bits
8..11" was never implemented and is corrected here.

### New opcodes

| Value | Name | Fields | Completion |
| --- | --- | --- | --- |
| 12 | `CANCEL` | `addr` = target `user_data`; `flags` bit 0 inside `len` selects "cancel all" | `0` (cancelled), `-ENOENT`, `-EALREADY` |
| 13 | `LINK_TIMEOUT` | `offset` = duration in ns (0 = clear the chain deadline) | `0` once armed, `-EINVAL` outside a chain with `SQE_F_LINK` |

`CANCEL` and `LINK_TIMEOUT` are always `Inline`: they never become pending and
never need a worker.

### Manifest grant

`Grant` gains `ringpoll: bool`, attenuated by the policy rule exactly like
`trace` and `spawn`. The spawn path installs one `KIND_RINGPOLL` capability per
granted unit; `ring_setup` consumes one. A process without the grant that asks
for `RING_SETUP_SQPOLL` gets `EPERM`, and the ring is still created (no
capability is consumed). This is the same "no ambient authority" shape as
ADR-0036, and it bounds the number of poll threads a rogue program can create
to the number of grants its manifest allows.

## Admission

`ring_enter` keeps the ADR-0018 shape and extends it. For each SQE in the batch,
in order:

1. **Copy once.** The 64 bytes are copied into a private `[u8; 64]` and decoded
   from that copy. The shared slot is never read again — not at admission, not
   at completion, not when a linked SQE is started later.
2. **Snapshot for deferred admission.** A linked successor's private copy is
   retained in a kernel `Box<[u8; 64]>` until its predecessor completes. This is
   what makes linking safe: a producer that overwrites the SQ slot after
   `sq_head` advances cannot change an operation that has not started yet.
3. **Validate.** Opcode range, reserved fields zero, unknown flag bits zero,
   `CANCEL`/`LINK_TIMEOUT` field rules, and the batch-level chain shape. A
   violation produces a negative CQE for that SQE and does not abort the batch.
4. **Resolve capabilities.** Each handle is resolved through the process handle
   table with the right the opcode requires. A fixed-file index resolves
   against the ring's table and checks the *stored* rights with the same right
   the handle path checks. There is no path that skips a right check.
5. **Pin user memory.** For an operation with a user buffer:
   - pre-fault every page in the caller's context (`AddressSpace::handle_fault`
     for a demand-zero page, exactly as a faulting user access would);
   - pin the range (refcounted, see
     [Fixed buffers](#fixed-buffers-and-files));
   - fail with `EFAULT` if a page is not mapped, is not user memory, or the
     range crosses `USER_SPACE_END`.
   A pinned page may not be unmapped **or re-protected** until it is released,
   which is what makes the worker's direct-map copy safe.
6. **Charge a slot.** `pending_cap`, the global budget, and the per-ring limit
   are checked. Failure returns an *immediate* `-EAGAIN` CQE for that SQE, not a
   dropped SQE, so a producer can retry.
7. **Attempt the operation.** `Inline` operations run now and post through the
   normal completion path. Others transition `Pending` and are handed to their
   engine.
8. **Publish `sq_head`.** The head is advanced (Release) as each SQE is *copied
   and admitted*, not when it completes, so the producer can refill the SQ while
   operations are still in flight.

`sq_head` and `cq_tail` remain single-writer by construction at every point,
and the four-index acquire/release protocol is unchanged.

### Why this is not TOCTOU, part two

ADR-0018 covered "the SQE bytes may change". There are three more races that
asynchronous execution introduces, and the admission rules above close them:

| Race | Closed by |
| --- | --- |
| The user frees or remaps the buffer while a pending op is running | pin at admission; `unmap`, `vmo_unmap`, and `mprotect` return `EBUSY` on an overlapping pin |
| The user drops the handle while a pending op is running | resolve to `KernelObject` at admission and hold it; the op uses its own reference, not the table slot |
| The process exits while a worker is copying | the op holds `Arc<Process>` until it finishes; `Process::drop` therefore cannot tear the address space down early |

The last one is also why `Process::drop` gains a sweep: it cancels and waits for
every pending operation of every ring in the handle table before it reaches
`address_space.teardown()`.

## Execution paths per opcode

| Opcode | Admission attempt | If it would block | Final copy |
| --- | --- | --- | --- |
| `NOP` | complete `0` | — | — |
| `READ` (VMO) | copy direct-map to pinned pages | — | submitter |
| `READ` (file) | page-cache hit: copy | worker: fill the cache from `BlockDevice` | worker |
| `WRITE` (VMO) | copy direct-map | — | submitter |
| `WRITE` (file) | page-cache hit: write through | worker | worker |
| `CHANNEL_SEND` | room: enqueue prepared message | full: register on the receiver's wait list | — (data staged at admission) |
| `CHANNEL_RECV` | message queued: pop and copy | empty: register on our end's wait list | submitter or worker |
| `TIMEOUT` | — | always: timer wheel entry | timer IRQ |
| `FUTEX_WAIT` | word differs: `-EAGAIN` | register on the futex key + deadline | waker or timer IRQ |
| `WAIT_SIGNAL` | already set: clear and complete | register; deadline optional | waker or timer IRQ |
| `SOCKET_CONNECT` | SYN queued, wait for the handshake | register on the socket's wait queue | net thread marks ready, worker copies nothing |
| `SOCKET_ACCEPT` | completed connection available | register on the listener's wait queue | worker |
| `SOCKET_SEND` | window has room: send | register; worker retries | worker |
| `SOCKET_RECV` | data available: copy | register; worker retries | worker |
| `CANCEL` | act on pending ops now | — | — |
| `LINK_TIMEOUT` | arm/clear the chain deadline | — | — |

### `TIMEOUT` is a timer entry, not a sleeper

The scheduler already owns a wheel (`centaur_sched::TimerWheel`) with
`insert(deadline, id)` and `advance(now) -> Vec<Timer>`. A pending `TIMEOUT` is
one entry whose action is "complete op token X with `0`". This requires a
`TimerAction` variant, so `centaur-sched` gains:

```rust
pub enum TimerAction { WakeThread(u64), CompleteOp(u64) }
```

`TimerWheel::advance` returns entries with their action; `sched::on_tick`
dispatches `WakeThread` to `wake` and `CompleteOp` to
`ring::on_timeout(token)`. `ring::on_timeout` performs the `Running|Waiting ->
Completed` CAS and pushes to the stash. Mixed-kind ordering and wraparound are
host-testable in `centaur-sched` with no kernel code.

This removes the need for a sleeping thread per timeout, which is what makes
10 000 concurrent timers cheap.

### Wait registration without touching every object

A pending operation must be woken by an object's state change without a thread.
Extending the kernel's wait lists is the smallest change that works:

```rust
// crates/centaur-lock/src/lib.rs
pub struct Waiter { pub id: u64, pub kind: WaiterKind }   // Thread | Op
pub enum WaiterKind { Thread, Op }
```

`WaitQueueState` stores `Waiter`s instead of `u64`s. `kernel/src/sync.rs`'s
`WaitQueue::wake_one`/`wake_all` dispatch: `Thread` goes to `sched::wake`,
`Op` goes to `ring::on_ready(token)`, which pushes the operation to the worker
queue (final copy) or completes it (control result). The four places that use
`IrqSpinLock<WaitQueueState>` directly (`channel.rs`, `pipe.rs`, `signal.rs`,
and `futex.rs`'s key table) switch to the wrapper, so **every existing wake site
keeps calling `wake_all()` unchanged**.

The alternative — a separate global registry mapping object to pending ops —
was rejected because it duplicates the "who waits" state that already exists and
can drift from it.

### Workers

One fixed pool, not a thread per operation:

- `IO_WORKER_COUNT = 2` kernel threads (`Class::Normal`) called `io-worker/0`
  and `io-worker/1`, sharing one FIFO queue. Two is enough for one block device
  and one network stack; more threads only add contention on the FS shard locks
  and the single TCP stack.
- A worker takes a token, CASes `* -> Running`, runs the opcode's blocking
  attempt, then either completes it or re-arms it on its wait list.
- A worker never blocks indefinitely: every blocking call it makes (block I/O,
  page-cache fill) already has an internal deadline (`COMPLETION_TIMEOUT_MS` in
  `virtio_blk`). Socket retries are non-blocking attempt + re-register.
- Workers are kernel threads and therefore have no user CR3. All user memory is
  touched through the *address space of the owning process*: pin plus
  `AddressSpace::translate` plus the direct map, exposed as
  `usercopy::copy_from_user_in(&AddressSpace, addr, buf)` and its `to_user`
  twin. The exception-table path stays for the submitting thread. This is the
  reason step 5 of admission pins, and the reason `mprotect` must honour pins.

## Completion

### The stash

Completions are not written to the CQ by whichever context finished the work.
They are pushed to a per-ring bounded FIFO (`CompletionStash`, 16-byte records)
under `IrqSpinLock`, and a single drainer appends them to the CQ in order. One
lock, O(1) push, no lock held across a blocking call, FIFO by construction.

```
complete(op, result):
    push {user_data, result, flags} onto stash      # one IrqSpinLock
    if stash was empty: wake ring_wait waiters
    drain_stash_if_allowed()                        # not from interrupt context
```

`drain_stash` pops while the CQ has room (`cq_tail - cq_head < cq_entries`),
writes the CQE, and publishes `cq_tail` with Release. On a full CQ it stops and
increments `cq_overflow` per undeliverable completion **only when the stash
itself overflows**, which keeps ADR-0017 §5's contract ("counted, never
corrupting") while making loss the exception rather than the rule:

- the stash holds at most one record per admitted operation, and its capacity is
  `pending_cap`, so an asynchronous completion can never be dropped for lack of
  a stash slot;
- an immediate completion is only posted when the CQ has room (the producer is
  right there and can be told to drain), so `cq_overflow` cannot advance for a
  well-behaved producer;
- `cq_overflow` still guards the pathological case: a producer that submits
  thousands of linked or immediate completions without ever draining. It counts,
  and the CQ boundaries are unchanged.

`drain_stash` is called at `ring_enter` entry and exit, at `ring_wait` entry,
after every worker completion, and after every wait-queue wake path. It is
*not* called from an interrupt context beyond the stash push, because the IRQ
must stay short and the waiter will drain.

### Ordering guarantees

- Per ring, completions are appended in the order they reached the stash.
- Two operations on the same object complete in the order their state changed.
- Across rings there is no order, and none is promised.
- A linked chain never completes a successor before its predecessor, because the
  successor is not admitted until the predecessor's result is known.

## CQ wait primitive

```rust
ring_wait(handle, min_complete, timeout_ns, flags)
```

1. Resolve the ring with `READ|WRITE` and reject unknown flags.
2. Drain, then read `cq_tail - cq_head` and `pending`.
3. If `available >= min_complete` (or `min_complete == 0` and
   `available > 0`), return `available`.
4. If `pending == 0`, there is nothing left to wait for: return `available`.
   This is the `-ETIME`-free "everything already finished" case.
5. Otherwise register on `RingShared::cq_waiters` **with interrupts disabled**,
   re-drain, and re-check. A completion that landed between the check and the
   registration is therefore either observed or wakes the registered thread;
   there is no lost-wakeup window. Then sleep with `sched::sleep_until` if
   `timeout_ns != 0`, or block until woken if it is `u64::MAX`.
6. On wake, remove ourselves from the queue and loop from step 2.

Wakers use `wake_all`, not `wake_one`: a `min_complete` of 8 needs up to 8
sleepers, and the list is short. Over-waking is harmless because every woken
thread re-checks.

No polling. The R6 `Ring::wait` implementation (`sleep_ns(1_000_000)` in
`userland/centaurlib/src/ring.rs`) disappears in R7.3.

## SQ-poll thread

### Single SQ consumer

The lock-free SQ protocol requires exactly one consumer, because only one
context may advance `sq_head`. R7 keeps that invariant by construction:

- with SQPOLL off, the submitting thread is the consumer;
- with SQPOLL on, the poll thread is the consumer, and `ring_enter` refuses
  `to_submit != 0` with `EINVAL`;
- the transition happens once, under the ring's setup lock, and is reported to
  userland through header bit `RING_HDR_SQPOLL`.

A user of SQPOLL therefore publishes SQEs and rings the doorbell
(`ring_enter(handle, 0, 0, RING_ENTER_WAKE)` only when the thread may be asleep,
or always — it is idempotent). `ring_wait` still waits for completions in the
normal way.

### Lifecycle and idle timeout

```
Starting ──► Polling ──(no work for 500 µs)──► Yielding ──(no work for 10 ms)──► Sleeping
                ▲                                  │                              │
                └────────────── work or doorbell ──┴──────────────────────────────┘
```

- `Polling` spins on `sq_tail` (a load, not a syscall) and admits up to 32 SQEs
  per pass, then calls `sched::yield_now()` so a poll thread cannot monopolise a
  CPU.
- `Yielding` sleeps one tick between passes; `Sleeping` blocks on the ring's
  `sq_poll_waiters` queue and is woken by the doorbell, by `ring_enter` with
  `RING_ENTER_WAKE`, by a waiter, or by nothing at all (it wakes every
  `RING_POLL_IDLE_WAKE_MS = 100` as a safety net so a missed doorbell is a
  100 µs-to-10 ms latency hit, not a hang).
- The idle timeout is why an SQPOLL ring costs nothing when a program is idle:
  an interactive shell that sleeps on a channel does not burn a CPU.
- On ring teardown the thread observes `poll == Stopping`, drains nothing,
  exits, and is reaped by `sched::reap`. A `Weak<RingShared>` (not `Arc`) is
  held, so the registry does not keep a destroyed ring alive.

**Cost, stated plainly:** `sched::reap` retains kernel stacks, so every SQ-poll
thread that exits leaks its 32 KiB stack for the life of the boot. R7.2 caps
live SQ-poll rings at `MAX_SQPOLL_RINGS = 8` and returns `ENOMEM` beyond that.
Making thread stacks reclaimable is a separate change with its own risks.

### Why a thread per ring, not one thread for all rings

A shared poller would add a scheduling hop between the SQ and the work and would
let one busy ring delay another. The grant model bounds the thread count, and
the idle timeout bounds the cost. The rejected alternative is recorded in
ADR-0039.

## Linked SQEs

### Shape

Chain membership is a flag on the *predecessor*:

```
SQE 0  NOP          SQE_F_LINK      runs first
SQE 1  LINK_TIMEOUT offset = 5 ms   arms the deadline for the rest
       SQE_F_LINK
SQE 2  WRITE        SQE_F_LINK      runs only if 0 and 1 succeeded
SQE 3  READ                         last member: no LINK flag
```

Rules:

1. A chain must be fully contained in one `ring_enter` batch. A batch whose last
   SQE has `SQE_F_LINK` set is malformed: that SQE completes with `-EINVAL` and
   its implied successor is not consumed.
2. Members are admitted one at a time. The successor's SQE is a private kernel
   copy, decoded only when it starts.
3. A member that completes with a negative result **fails the chain**: every
   not-yet-started member completes with `-ECANCELED` without executing, in
   order, and the chain's deadline is cancelled.
4. `LINK_TIMEOUT` completes `0` when it arms, and sets `chain.deadline`. When the
   deadline passes while a member is pending, the chain fails with `-ETIME`:
   the in-flight member is cancelled (best effort, see below) and the rest
   complete `-ECANCELED`. A second `LINK_TIMEOUT` replaces the deadline; a
   duration of 0 clears it.
5. A chain that is cancelled (`CANCEL` matching a member's `user_data`) fails
   the same way, from the cancelled member onwards.
6. Chains do not nest. A member carries the chain's `Arc<LinkChain>`; there is
   no per-SQE parent pointer.

### State

```rust
struct LinkChain {
    state: AtomicU8,        // Running | Failing | Done
    remaining: AtomicU32,
    deadline: AtomicU64,    // 0 = none
    timer: Mutex<Option<TimerId>>,
}
```

`remaining` is the number of members not yet completed. The last completion
releases the deadline. Successor admission happens in the completing context
(worker, submitter, or timer IRQ for a control-only member), which is safe
because admission of a *snapshot* takes no user pointer and no SQ slot.

## `CANCEL`

```
CANCEL { addr = target user_data, len = 0 | 1 (all), handle = 0 }
```

- Matches pending operations on the calling ring whose `user_data` equals `addr`.
  With `len == 1` it matches every pending operation on the ring.
- `user_data` must therefore be unique among in-flight operations for an
  unambiguous cancel. The `centaurlib` runtime already allocates a monotonic
  token per submission, so it satisfies this by construction; the requirement is
  documented in `docs/src/ipc.md`.
- Result: `0` if at least one operation was cancelled, `-ENOENT` if none
  matched, `-EALREADY` if a match had already passed the point of no return.
- `CANCEL` always completes inline; it is never pending, so a cancel storm cannot
  exhaust the pending table.
- Best effort, stated honestly: an operation that is `Running` inside a worker
  cannot be interrupted mid-copy or mid-`read_blocks`. The worker's next
  cancellation point (`Running -> Completed` attempt) observes
  `cancel_requested` and reports `-ECANCELED`; the completion of the underlying
  I/O still happens and its data is discarded. `-EALREADY` means "too late, it
  will complete normally". This is the same trade-off every ring API makes and
  is documented rather than hidden.

## Fixed buffers and files

### Fixed buffers

`ring_register(kind 0)` keeps today's `RingBuffer { addr, len }` contract
(page-aligned, 1 MiB maximum, all pages mapped, pinned) and adds:

- **Refcounted pins.** `AddressSpace`'s pin set becomes
  `BTreeMap<(u64, u64), u32>`. Two registrations of the same range, or a
  registration overlapping a transient pin, coexist instead of returning
  `EBUSY`.
- **`mprotect` honours pins**, exactly like `unmap`: a re-protection of a pinned
  page returns `EBUSY`. This is required because a worker copies through the
  direct map and would otherwise observe a page that changed protections
  mid-operation.
- **`ring_register(kind 2)` releases the pins of the calling address space** and
  clears the table. Teardown also releases them, because the address space is
  destroyed with them.
- An SQE using `buf_index != 0xFFFF` must still leave `addr`/`len` zero, and
  using an index that is not registered is `-EINVAL` (already the rule).

Transfer caveat: the ring capability carries `TRANSFER`. Registrations belong to
the *creating* address space; a transferred ring keeps its registrations but the
receiving process cannot release them (`ring_register(kind 2)` from another
address space returns `EPERM`). Documented in `docs/src/ipc.md`.

### Fixed files

`ring_register(kind 1)` copies up to `MAX_FIXED_FILES = 256` handle values,
resolves each one in the caller's table **once**, and stores
`{ object: KernelObject, rights: Rights }`. An SQE with `SQE_F_FIXED_FILE` uses
`handle` as an index (so the `u64` handle field doubles as the index; the high
32 bits must be zero).

- Rights are captured at registration. A later `cap_drop` of the original handle
  does not revoke the registration; use kind 3 to release. This is deliberate
  (it is what makes registration useful) and is stated in the docs.
- The per-operation check is unchanged in *substance*: `READ` on a fixed file
  still requires `READ` in the stored rights. Registration is not a rights
  bypass.
- Unregistering drops the kernel objects, which closes channels/sockets/files
  through the normal `Drop`.

## Fairness between rings

Four shared resources, four rules:

1. **Worker queue.** FIFO, but a worker serves at most `RING_WORKER_BURST = 32`
   consecutive operations from one ring before moving to the next ring that has
   work (round-robin over a list of "hot" rings). A ring with 4096 queued reads
   therefore cannot starve a ring with one accept.
2. **Pending budget.** Global `MAX_PENDING_OPS = 16384`, per ring `pending_cap`.
   Exhaustion is `-EAGAIN` on the offending SQE only; other rings are
   unaffected.
3. **SQ-poll threads** are `Class::Normal` with a normal slice, and yield after
   every 32-SQE pass, so the scheduler's existing aging and round-robin apply.
   A poll thread in `Sleeping` costs nothing.
4. **`ring_wait` drain** is bounded by `cq_entries` per call, so a waiter cannot
   hold a CPU draining an unbounded backlog, and completions for other rings are
   not delayed by it.

Fairness is a security property as much as a performance one: a process with
grants must not be able to make another process's ring time out. The qtests in
R7.2 include a two-process starvation case.

## Destruction and teardown

**Ring handle dropped with operations in flight.**

1. `Ring::drop` sets `poll = Stopping`, wakes the poll thread and the CQ
   waiters, then calls `RingShared::cancel_all()`.
2. Every pending operation transitions to `Completed` with `-ECANCELED`,
   unpins, and drops its `Arc<Process>` and `Arc<RingShared>`.
3. The stash is discarded. Completions nobody reads are freed, not written into
   the CQ: the mapping may already be gone from the user side.
4. `RingShared` is freed when the last operation's `Arc` drops, which is also
   when the VMO is freed. The slot table and the stash are therefore alive for
   exactly as long as somebody can post into them.

**Process exit with operations in flight.** `Process::drop` iterates the handle
table, calls `cancel_all()` on every `KernelObject::Ring`, and only then tears
down the address space. Pins are released by the cancels; the `Arc<Process>`
held by an operation is what keeps `Process::drop` from running earlier.

**The address space must not be destroyed under a worker.** This is the one
invariant that a future reader must not break. It is enforced by
`Arc<Process>` and by the cancel sweep, and it is tested by killing a process
with a page-cache-miss read and a socket accept in flight.

## Limits and memory accounting

| Limit | Value | Cost |
| --- | --- | --- |
| `MAX_PENDING_OPS` (global) | 16384 | at most ~2 MiB of slot storage |
| `pending_cap` (per ring, default) | 256 | ~32 KiB per ring |
| `pending_cap` (per ring, maximum) | 16384 | ~2 MiB, charged globally |
| `MAX_FIXED_FILES` | 256 | 256 `Arc<KernelObject>` per ring |
| `MAX_SQPOLL_RINGS` (live) | 8 | 8 threads, 256 KiB of stacks |
| `RING_WORKER_BURST` | 32 | — |
| `IO_WORKER_COUNT` | 2 | 2 threads, 64 KiB of stacks |
| completion stash | `pending_cap` records | 16 bytes each |
| async buffer pages per op | 256 (1 MiB) | pin entry per range, not per page |

The pending budget is charged at setup for the table and per operation for the
slot, so `pending` in the header always equals the number of charged slots.

## Security review

- **New syscalls and arguments.** `ring_wait` resolves the ring with
  `READ|WRITE`, validates `flags`, and clamps `timeout_ns` to the timer wheel's
  range. `ring_register`'s kind is validated before any copy; `count` is bounded
  (64 buffers, 256 files); the item array is copied once with a length bound.
- **SQPOLL is a privileged grant.** Without it, no kernel thread is created on
  behalf of a process. With it, the poll thread only ever reads the ring that
  granted it; it cannot be pointed at another ring or another address space.
- **Fixed files cannot escalate.** Stored rights are the handle's rights at
  registration; every operation still checks its own required right.
- **Pinned user memory.** A process can pin at most `MAX_PINNED_BYTES` (the
  existing per-space limit) and pins can block page reclaim only up to that
  bound. A pin cannot be created over kernel memory: `USER_SPACE_END` is
  enforced at admission.
- **Cancellation cannot be used to free another process's operation.** The
  pending table is per ring, and `CANCEL` only scans the calling ring.
- **Fairness limits are DoS limits.** The per-ring pending cap, the worker
  burst, and the global budget mean one ring cannot make another ring's
  operations time out.
- **No new unsafe surface in the copy path** beyond the direct-map arithmetic
  that already exists in `frame::phys_to_virt`; every new `unsafe` block in R7.2
  gets a `// SAFETY:` comment naming the pin and the `Arc<Process>` invariant.

## Host-testable crates

Everything that can be pure is pure, per the repository rules:

| Crate | New module | Tests |
| --- | --- | --- |
| `centaur-ring` | `pending.rs`: generation-tagged slot table with a free list | no double free, no ABA across generation wraparound, capacity accounting (property tests) |
| `centaur-ring` | `state.rs`: the operation state machine | exhaustive transition table; "exactly one completer wins" as a property test over all interleavings of cancel/complete/arm |
| `centaur-ring` | `stash.rs`: bounded completion FIFO | FIFO order, overflow accounting, wrap at capacity, never writes past its bound |
| `centaur-ring` | `link.rs`: chain bookkeeping | successor gating, failure propagation, deadline expiry, last-member release |
| `centaur-sched` | `TimerAction` | mixed wake/complete ordering, timeout expiry, cancellation of a complete action, wraparound |
| `centaur-lock` | `Waiter`/`WaiterKind` | thread and op waiters coexist, `push` deduplicates per kind, drain preserves order |

Loom models (extending `crates/centaur-ring/src/loom_model.rs`):

1. stash: one producer per CPU and one drainer, no lost or duplicated record;
2. state machine: two threads racing cancel against completion always produce one
   terminal transition;
3. slot table: alloc/free from two CPUs never hands the same slot to two ops;
4. SQ tail handoff: the single-consumer rule holds when a poll thread replaces
   the submitter (a second consumer is a compile-time or runtime error).

## Tests

Kernel qtests, new case `r7-ring` (plus additions to `normal`):

1. **Malformed corpus, extended.** Today's corpus plus: `SQE_F_LINK` on the last
   SQE of a batch, a fixed-file index out of range, a `CANCEL` with a non-zero
   handle, `LINK_TIMEOUT` without a chain, reserved flag bits, a `buf_index`
   naming an unregistered slot, and a 1 MiB+1 length. Every one must produce a
   negative CQE, and the kernel must keep running.
2. **Cancel races.** N pairs of `TIMEOUT` ops; thread A cancels while thread B
   submits and completes. Exactly one CQE per op, result in
   `{-ECANCELED} ∪ {real}`, `pending` returns to zero, `cq_overflow` stays zero.
3. **Link chains.** A five-member success chain; a chain whose third member
   fails (members 4 and 5 get `-ECANCELED` and are not executed — verified by a
   side effect counter); a chain with `LINK_TIMEOUT` that expires
   (`-ETIME` + the rest cancelled); a chain longer than the SQ wraps correctly.
4. **Ring destroyed with operations in flight.** Create a ring, submit a
   `TIMEOUT` of 200 ms and an `ACCEPT` with no listener, drop the handle, and
   assert the pending count returns to zero, the objects are released, and the
   thread count returns to baseline.
5. **10 000 concurrent pending operations.** One ring with
   `pending_cap = 16384`, 10 000 `TIMEOUT` ops of 50 ms, `ring_wait(10000,
   2 s)`; assert 10 000 CQEs, `pending == 0`, and elapsed time under 60 ms above
   the requested 50 ms (KVM) — i.e. timers overlap.
6. **Fixed files and buffers.** Register a file and a buffer, run 1000 reads
   through both, unregister, and verify the handles are closed and the pins are
   released.
7. **SQ-poll.** Without the grant: `EPERM` and no thread. With the grant: submit
   via the SQ only, ring the doorbell, observe completions; assert the thread
   sleeps after 10 ms idle (through a header/`Info` counter) and that
   `ring_enter(to_submit != 0)` returns `EINVAL`.
8. **Fairness.** Two rings, one with a continuously full worker queue, the other
   with one operation per millisecond; the slow ring's operation must complete
   within a bound stated by the test (not a wall-clock flake: bound it by
   operation count, e.g. "before the busy ring completes 512 more").
9. **CQ overflow still counted.** A tiny CQ, a producer that never drains, and
   more immediate completions than the CQ holds: `cq_overflow` advances and
   guard bytes around the VMO are unchanged.
10. **Process death.** Kill a process with a page-cache-miss read and a socket
    accept in flight; the kernel must not fault, and the pending count and pins
    return to zero.

## Benchmarks (R7.4) and honest claims

Measured under KVM, after R1's KVM work, with the methodology of ADR-0030:

| Case | What it proves |
| --- | --- |
| sync `nop` syscall | baseline |
| ring NOP at batch 1, 32, 128 | amortisation; **batch 1 is expected to lose** |
| ring NOP with SQ-poll at batch 32 | the syscall disappears from the path |
| 4 KiB page-cache read, sync vs ring | the ring wins on in-flight depth, not on one read |
| echo server, 10k connections, ring vs thread-per-connection | the memory/thread cost of one thread per op |

Goal: at batch >= 32 the ring costs less than half a syscall per operation.
Budget: ~3 atomics + a 64-byte copy + a 16-byte decode per SQE (admission) with
one syscall per batch. If the goal is missed, profile with Hoofprint and fix the
hot spot rather than reword the claim.

The document that reports these numbers must state where the ring does **not**
win. Known already:

- **Batch 1.** One SQE pays a syscall *and* the shared-memory write/drain. It
  cannot beat a syscall that does the same work.
- **A single latency-bound read.** One 4 KiB page-cache hit is cheaper as a
  syscall. The ring's advantage only appears when several operations are in
  flight or SQ-poll removes the entry cost.
- **Inline-only workloads.** If every operation completes during admission, the
  ring is a more expensive syscall plus bookkeeping.

`docs/src/ipc.md` currently reports 4166/1882/1589 cycles and calls the ring a
win; R7.4 must rewrite that paragraph with the new numbers and the losses above.

## Implementation plan

R7.2 (kernel):

```
crates/centaur-ring/src/{pending,state,stash,link}.rs   new pure modules + tests
crates/centaur-ring/src/loom_model.rs                   three more models
crates/centaur-sched/src/lib.rs                         TimerAction, wheel tests
crates/centaur-lock/src/lib.rs                          Waiter/WaiterKind
crates/centaur-abi/src/lib.rs                           flags, opcodes, syscalls 69, ABI 14
crates/centaur-manifest/src/lib.rs                      ringpoll grant
kernel/src/ring/mod.rs                                  split: admission, teardown
kernel/src/ring/op.rs                                   per-opcode attempt/complete
kernel/src/ring/worker.rs                               worker pool + fairness
kernel/src/ring/poll.rs                                 SQ-poll threads
kernel/src/waitq.rs                                     async waiter dispatch
kernel/src/{channel,pipe,signal,futex}.rs               switch to the wrapper
kernel/src/mm/address_space.rs                          refcounted pins, mprotect EBUSY
kernel/src/mm/usercopy.rs                               copy through an AddressSpace
kernel/src/process.rs                                   Arc hand-out, exit sweep
kernel/src/syscall.rs                                   setup/enter/wait/register
```

R7.3 (userland): `centaurlib::rt` submits without blocking, `wait_many` becomes
event-driven through `ring_wait`, futures become cancellation-safe, and the
executor grows its own timer wheel.

R7.4 (measurement): the table above, `xtask bench` metrics, and the doc/CHANGELOG
rewrite.

### Compatibility

- The v1 wire format is unchanged; only `flags` bits that were required to be
  zero gain meaning, plus two opcodes and two header words.
- `ring_enter`'s `min_complete` becomes "wait after admission", which is what v1
  callers already asked for; `to_submit`/`min_complete` validation for the
  SQPOLL case is the only new failure.
- `ring_register` gains one argument; the old shape is kind 0.
- ABI version 13 -> 14, with the syscall reference regenerated by
  `cargo xtask gen-syscall-docs` in R7.2.

## Risks

1. **The wait-list change is broad.** `WaitQueueState` is used by channels,
   pipes, signals, sockets, process exit, the trace buffer, virtio-blk, and
   NVMe. The `Waiter` enum is mechanical, but a missed `wake` site becomes a
   hung operation. Mitigation: the wrapper keeps every call site's signature
   identical, and the qtests cover one opcode per object type plus a timeout on
   each.
2. **10 000 pending ops is a real memory commitment.** The slot table is charged
   at setup; a program that asks for 16 384 slots and uses none still pays ~2 MiB.
   Accepted: it is explicit and bounded.
3. **Two workers may be too few.** A slow page-cache fill on a busy disk could
   delay socket retries. If R7.4 shows it, the pool becomes per-CPU with the same
   interface; the fairness burst already prevents per-ring starvation.
4. **Cancellation is best effort** and cannot stop an in-flight device request.
   Real users sometimes expect otherwise; the docs must say it.
5. **SQ-poll thread stacks leak on exit** (32 KiB each, capped at 8 live rings).
   Fixing `sched::reap` to free stacks safely is out of scope.
6. **Timer-driven completions add work to the timer IRQ.** A profile of
   `on_tick` under 10 000 timers is part of R7.4; if the wheel's `Vec<Timer>`
   allocation in `advance` is visible, it becomes an intrusive list.
7. **`Arc<Process>` in every pending op** costs a refcount pair per submission.
   It is the mechanism that prevents a use-after-free; it is not optional.

## Open decisions for approval

1. **Pending budget numbers.** Global 16 384, per-ring default 256, per-ring
   maximum 16 384, slot table allocated at setup. Alternative: grow the table on
   demand (more code, less waste for small rings).
2. **Worker pool of two fixed kernel threads.** Alternative: one per CPU
   (better isolation, more contention on the single block device and the single
   TCP stack).
3. **User memory through pins plus the direct map** (`usercopy` gains an
   address-space variant), and `mprotect` returning `EBUSY` on a pinned page.
   Alternative: switch CR3 in the worker for the copy.
4. **One SQ-poll thread per ring, capped at 8 live rings**, gated by a
   `KIND_RINGPOLL` manifest grant, with `ring_enter(to_submit != 0)` returning
   `EINVAL` while it is active. Alternative: one poll thread per CPU serving all
   SQPOLL rings (no thread growth, one extra scheduling hop).
5. **Completion stash of `pending_cap` records, single drainer,** with
   `cq_overflow` still counting only genuine loss. Alternative: unbounded
   backlog (no loss ever, unbounded memory).
6. **ABI 14:** `ring_setup` gains `pending_cap`, `ring_wait` becomes syscall 69,
   `ring_register` gains `kind`, `RingSetup.flags` becomes an output feature
   mask, header offset 36 becomes `pending`.
7. **`CANCEL` matches on `user_data`** (unique among in-flight ops) and supports
   "cancel all"; it is always inline and best effort.
8. **`LINK_TIMEOUT` as an opcode** that arms a deadline for the rest of the
   chain, rather than a per-SQE timeout field (which would need a larger SQE or
   a repurposed field).

## Rejected alternatives

- **Thread per blocking operation.** Simple, and it is what ADR-0020 already
  does with `spawn_thread`. It costs a 32 KiB kernel stack and a scheduler entry
  per operation, which is the thing R7 exists to remove, and it makes 10 000
  concurrent operations impossible.
- **Multi-producer CQ with a CAS tail and reservation counter.** Removes the
  stash and its single poster, but adds an out-of-order publication protocol
  (`reserved` versus `published` cursors), makes overflow accounting racy, and
  costs a second loom model for a path that is not the bottleneck. The stash is
  one spinlock around a 16-byte push.
- **Polling workers for everything, including timers and signal waits.** Would
  turn 10 000 timers into a CPU-burning scan and make latency a function of the
  poll interval.
- **Copying the SQE only when the operation starts.** Would be cheaper at
  admission but hands the producer the ability to change an operation after
  `sq_head` advanced — exactly the TOCTOU that ADR-0018 forbids.
- **A userland-only reactor over a synchronous ring** (keep ADR-0017, fix the
  executor). Cannot provide cancellation, linking, or more than one concurrent
  blocking operation per ring, and does not reduce the measured cost.

## Implementation notes (R7.2)

What landed, and where it differs from the design above:

| Design | Implemented | Why |
| --- | --- | --- |
| `Waiter::{Thread, Op}` in `centaur-lock` | a sibling `OpWaiters` token list per object, woken next to the thread queue | a `WaitQueueState` change would touch every queue user in the kernel; two lists are smaller and a wake site cannot be forgotten silently |
| `TimerAction::{WakeThread, CompleteOp}` in `centaur-sched` | a `TimerWheel` owned by the ring module; the interrupt queues expired tokens and a thread completes them | no completion path runs in interrupt context, which is what makes unpinning and allocation safe |
| per-ring generation-tagged slot table | one global `BTreeMap<token, Arc<PendingOp>>` with never-reused tokens | no ABA by construction; `O(log n)` and one lock per wakeup, revisited if R7.4 shows contention |
| cancel requests inside a running operation | cancel succeeds only for `Pending`/`Waiting`; `-EALREADY` otherwise | simpler, and still exactly one completion per operation |
| chain successor by process id | the chain owns `Arc<Process>` from admission and followers are admitted from the worker queue | keeps the self-tests (which have no registry entry) honest and removes a registry lock from every chain step |
| `RING_FEATURE_*` mask, `pending_cap`, `ring_wait`, register kinds | as designed | — |
| SQ-poll thread per ring, capped at 8 | as designed, with `poll::live()` and an `EINVAL` for `to_submit != 0` while it owns the queue | — |
| stash sized to `pending_cap` | as designed; `cq_overflow` only moves when the stash itself overflows | — |

Measured on this revision (KVM, one vCPU, the `normal` qtest): the synchronous
`nop` syscall costs 153 cycles/op and ring NOP batches of 1, 32, and 128 cost
about 1030, 480, and 400 cycles/op. The ring does not win at batch 1 and is still
about three syscalls per operation at batch 32; R7.3 (an event-driven reactor)
and R7.4 (measurement) are where the rest of the gap has to close.
