# IPC and shared memory

CentaurOS has no ambient authority. Every IPC operation starts from a
capability handle, and the kernel only performs the copy or the move that the
handle's rights allow. This chapter covers channels, signals, futexes, virtual
memory objects, and the asynchronous submission/completion rings built on top
of them.

## Channels

A channel is a pair of endpoints created by `channel_create`. Each endpoint is
a capability (`KIND_CHANNEL`); sending on side 0 appends to side 1's incoming
queue and vice versa. Each direction is a separate fixed-capacity FIFO of
16 messages, so a fast producer cannot consume unbounded kernel memory.

```
        process A                         process B
   +----------------+               +----------------+
   | endpoint 0     | -- message --> | incoming (16)  |
   | incoming (16)  | <-- message -- | endpoint 1     |
   +----------------+               +----------------+
        ^ handle                         ^ handle
        |  READ|WRITE|TRANSFER|DUP|WAIT   |
        +----------- capability ---------+
```

A message carries at most 4096 payload bytes and at most eight handles. The
sender copies the payload into kernel memory, validates each handle (it must
hold `TRANSFER`), and only then removes the handles and enqueues the message.
This ordering is visible in the failure cases: a full queue with
`CHANNEL_NONBLOCK` returns `EAGAIN` without moving anything, and a handle
without `TRANSFER` returns `EPERM` with the sender's table unchanged.

Handles are **moved**. If process A sends a VMO handle to B, A's handle is
dropped atomically with the enqueue and B receives a fresh handle attenuated to
`old_rights & requested_rights`. There is no implicit copy, so A cannot keep
using authority it gave away.

When the last handle to one endpoint is dropped, the endpoint is marked closed
and both endpoints' waiters are woken. A receiver drains queued messages and
then gets end-of-stream (`0`); a sender that was blocked on a full queue gets
`EPIPE`. Closing is therefore observable, not a silent black hole.

## Pipes and structured streams

A pipe is a kernel object with two capability ends over one 64 KiB byte ring.
`pipe_create` writes `[read, write]` handles to user memory; the read end
carries `READ|DUP|TRANSFER`, the write end `WRITE|DUP|TRANSFER`. There is no
separate read/write syscall: `read`/`write` dispatch on the handle kind, and
their fourth argument is reserved as `flags` (zero today).

A read returns one available chunk (at most 4 KiB), not a full caller buffer. A
write blocks while the ring is full. If the peer closes, a writer gets `EPIPE`;
when the last write end is dropped, a reader drains the ring and then gets
end-of-stream (`0`). Pipe ends are released when the last thread of a process
retires, before the zombie is reaped, so a blocked reader sees EOF without
waiting for `wait`.

The first byte of a stream negotiates its interpretation:

| byte | meaning |
| ---- | ------- |
| `0x00` | raw bytes |
| `0x01` | length-prefixed typed frames |

Raw producers keep working in text pipelines: a consumer strips the mode byte
and reads the rest verbatim. Structured frames live in `centaur-wire` and carry
`Int`, `Float`, `Bool`, `String`, `Path`, `Bytes`, `Duration`, `Size`, `List`,
`Record`, and `Table`. Decoding enforces a 1 MiB frame, a 65 536-value node
budget, depth 32, and bounded item/column/text counts; it never panics on
untrusted bytes. `centaurlib` exposes `stdin()`, `stdout()`, `emit(value)`,
`read_values()`, and handle-bound `StreamReader`/`StreamWriter`.

A child receives pipe ends as capability indices in `CENTAUR_STDIN`,
`CENTAUR_STDOUT`, and `CENTAUR_STDERR`; stderr is always raw. See
[ADR-0038](./../adr/0038-pipe-objects-and-stream-negotiation.md).

## Signals

A signal is a manual-reset event object. `signal_set` sets the flag and wakes
every queued waiter; waiting does not clear it. This gives broadcast semantics
without a lost-wakeup window: the waiter checks the flag, queues itself, and
blocks with interrupts disabled, so a setter cannot run in between.

`signal_wait` accepts a timeout in nanoseconds. `IPC_INFINITE` blocks forever,
zero polls once, and a finite value uses the scheduler's timer wheel and returns
`ETIMEDOUT`.

## Futexes

`wait_on(address, expected, timeout)` and `wake(address, n)` are the small
futex pair used to build userland locks. The wait is a compare followed by a
block; a value mismatch returns `EAGAIN` immediately, which is the standard way
to retry a locked acquire.

Wait buckets are keyed by the **physical** address of the 32-bit word, not the
virtual address. Two processes that map the same VMO at different virtual
addresses therefore share wakeups, which is what a futex used in shared memory
needs. Waiters are queued FIFO and `wake` releases the oldest `n`.

```
wait_on(addr, 0)                 wake(addr, 2)
   |                                |
   +-- value != 0 -> EAGAIN         +-- bucket FIFO -> [t1, t2] -> running
   +-- value == 0 -> block          +-- third waiter stays queued
```

## Virtual memory objects

A VMO is a page-aligned, physically contiguous range of zeroed frames owned by
the kernel and shared through `Arc`. `vmo_create` bounds the size to 16 MiB so a
single request cannot fragment physical memory indefinitely.

`vmo_map` requires `MAP` and the `READ`/`WRITE` bits that match the requested
protection. The mapping is recorded as a physical VMA, so both processes see the
same bytes and no copy is needed for shared memory. The mapping also holds an
`Arc` pin on the VMO, so dropping the capability handle while the range is still
mapped cannot free frames underneath userland. `vmo_unmap` refuses to remove a
page unless that VMO actually backs it, which keeps a VMO handle from becoming
authority over unrelated anonymous memory. `vmo_read` and `vmo_write` copy
through the direct map and require `READ` and `WRITE` respectively.

Because the frames are contiguous, mapping a range is a single `map_phys` call;
there is no scatter-gather list and no per-page kernel object. The trade-off is
that a very large VMO can fail with `ENOMEM` even when total free memory is
sufficient.

## Asynchronous rings

A ring is a shared VMO with a header page, a submission queue (SQ), and a
completion queue (CQ). `ring_setup(sq_entries, cq_entries, flags, out,
pending_cap)` validates the geometry, maps the ring into the caller, and returns
a `KIND_RING` handle plus a `RingSetup` record with the base address and offsets.
`RingSetup::flags` is a feature mask (`RING_FEATURE_LINK`, `CANCEL`,
`FIXED_BUFFERS`, `FIXED_FILES`, `SQPOLL`, `WAIT`).

The four indices are free-running `u32` counters masked by the queue size. The
release/acquire pairs make the slot data visible before its index. The SQ is
single-producer/single-consumer: only userland writes `sq_tail`, and exactly one
context (the submitting thread or the SQ-poll thread) writes `sq_head`. The CQ is
the mirror image: the kernel appends, userland consumes. `centaur-ring` has a
loom model of this protocol.

### Admission, not execution

`ring_enter` does **not** perform the operation. It copies each SQE once into
private memory (ADR-0018), validates it, resolves its capability, pre-faults and
pins its user buffer, and starts it:

- An operation that can finish immediately completes during the call. A `NOP`, a
  VMO read, a page-cache hit, a futex whose word already changed, or a channel
  receive with a queued message all behave like a syscall.
- An operation that would block becomes a **kernel-owned pending operation**. It
  has a never-reused token, an atomic state
  (`Pending | Waiting | Running | Completed | Cancelled`), its resolved object,
  its decoded arguments, and its pinned buffer. It completes when the thing it
  waits for happens, without a thread of its own.
- `sq_head` is published as each SQE is admitted, so the producer can refill the
  submission queue while earlier operations are still in flight.

Three execution classes: inline (the submitting thread), waiting (registered on
the object's wait list and completed by whoever changes that object), and worker
(one of two kernel threads, for page-cache misses and block I/O). A completion
that moves bytes into or out of user memory is finalised by the submitter or a
worker; a completion that carries only a result may come from a timer expiry or
the network service thread.

Completed operations are pushed to a bounded per-ring stash and appended to the
completion queue by a single drainer, so the queue keeps one writer. The stash
holds one record per pending operation, so an asynchronous completion is not lost
for lack of queue space; a producer that never drains still sees `cq_overflow`
advance, and the ring is never written past its end.

### ABI

```
ring_setup(sq_entries, cq_entries, flags, out, pending_cap) -> 0 | -errno
ring_enter(handle, to_submit, min_complete, flags)         -> submitted | -errno
ring_wait(handle, min_complete, timeout_ns, flags)         -> readable | -errno
ring_register(handle, kind, items, count)                  -> 0 | -errno
```

- `pending_cap` is the per-ring bound on concurrent operations (default 256,
  maximum 16384, charged against a global budget of 16384).
- `ring_enter` with `min_complete > 0` waits after admitting, which is what the
  first implementation already promised. `RING_ENTER_WAKE` rings the SQ-poll
  doorbell.
- `ring_wait` blocks until at least `min_complete` completions are readable (zero
  means "any"), with a nanosecond deadline; `IPC_INFINITE` waits forever. It
  registers on the ring's completion wait queue before re-checking, so a
  completion that lands during the call is never missed.
- `ring_register`'s `kind` selects registered buffers, fixed files, or releasing
  either table.

The SQE is 64 bytes:

| Offset | Field | Notes |
| --- | --- | --- |
| 0 | opcode (u8) | see below |
| 1 | flags (u8) | bit 0 `LINK`, bit 7 `FIXED_FILE`; other bits are `EINVAL` |
| 2 | reserved (u16) | must be zero |
| 4 | registered-buffer index (u16) | `0xFFFF` = none |
| 6 | channel handle count (u8) | |
| 8 | `user_data` (u64) | returned verbatim; must be unique while in flight |
| 16 | capability handle (u64) | or a fixed-file index with bit 7 |
| 24 | address (u64) | buffer, futex word, or `CANCEL` target |
| 32 | length (u32) | or expected futex value |
| 40 | offset (u64) | file offset, timeout, deadline, or handle-array pointer |
| 48 | reserved (16 bytes) | must be zero |

The CQE is 16 bytes: `user_data`, `result` (a byte count, zero, or a negative
errno), and `flags`.

Opcodes: `NOP`, `READ`, `WRITE`, `CHANNEL_SEND`, `CHANNEL_RECV`, `TIMEOUT`,
`FUTEX_WAIT`, `WAIT_SIGNAL`, `SOCKET_CONNECT`, `SOCKET_ACCEPT`, `SOCKET_SEND`,
`SOCKET_RECV`, `CANCEL`, and `LINK_TIMEOUT`. The socket opcodes use the same
rights (`CONNECT`, `ACCEPT`, `SEND`, `RECV`) and the same capability table as the
socket syscalls.

`TIMEOUT`, `FUTEX_WAIT`, and `WAIT_SIGNAL` do not resolve a handle. A `TIMEOUT`
is a timer-wheel entry that completes with `0`; a futex or signal wait completes
with `0` when woken and `-ETIMEDOUT` when its deadline passes.

### Linked chains

An SQE with `LINK` marks the next entry as its successor. Members start one at a
time: the successor is admitted only after the current member completes with a
non-negative result, and a failure completes every remaining member with
`-ECANCELED` without executing it. A chain must fit inside one `ring_enter`
batch; a batch whose last SQE has `LINK` completes that SQE with `-EINVAL`.

`LINK_TIMEOUT` arms a deadline for the rest of the chain: a duration of zero
clears it, and an expiry stops the chain. An operation already in progress is not
interrupted; the deadline stops the members that have not started.

### Cancellation

`CANCEL` matches pending operations of the calling ring by `user_data`, so a
`user_data` value must be unique among in-flight operations. It always completes
inline with `0` when it cancelled at least one operation, `-ENOENT` when nothing
matched, and `-EALREADY` when the target had already started. An operation that
is running — inside a device request, for example — is not interrupted; the
cancel is too late. A cancelled operation always reports `-ECANCELED`, and the
atomic state machine guarantees exactly one completion under any race.

### Registered buffers and fixed files

`ring_register` kind 0 pins page-aligned buffers; kind 1 registers up to 256
fixed files, resolving each handle once and capturing its rights. An SQE with
`FIXED_FILE` uses `handle` as an index into that table, and every operation still
checks the right it needs. Kind 2 and 3 release the tables.

Pins are reference counted. A pinned page cannot be unmapped **or re-protected**
until it is released, because a worker copies through the physical direct map and
must not see a protection change underneath it. An asynchronous operation pins
its own buffer for its lifetime, so a process that exits cannot free memory a
worker is copying.

### Submission-queue polling

With `RING_SETUP_SQPOLL` and a `KIND_RINGPOLL` grant consumed by `ring_setup`, a
kernel thread owns the submission queue: userland writes SQEs and rings the
doorbell (`ring_enter(handle, 0, 0, RING_ENTER_WAKE)`). While it runs,
`ring_enter` with `to_submit != 0` returns `EINVAL`, because only one context may
advance `sq_head`. The thread spins briefly, then yields, then sleeps after an
idle timeout, so an idle SQ-poll ring costs no CPU.

### `wait_many`

`wait_many(handles, count, mask, timeout_ns)` returns the index of the first
ready object selected by `mask` (zero selects every handle). It covers signals
(a set event), channel ends (a queued message or a closed peer), and rings (an
unread completion).

The call registers the calling thread on every selected object's wait queue,
re-checks readiness to close the lost-wakeup window, and then blocks once with
the deadline. A wakeup on any candidate releases it, so there is no polling
interval.

## Security rules

- Every operation resolves a handle; there is no raw object id.
- A send checks `WRITE`, a receive checks `READ`, a set checks `SIGNAL`, a wait
  checks `WAIT`, and mapping checks `MAP` plus the requested protection.
- A transferred handle must hold `TRANSFER`; rights only decrease.
- User buffers and handle arrays are length-checked before any copy, and the
  exception-table copy path turns a bad pointer into `EFAULT`, never a panic.
- The kernel copies channel payloads and VMO bytes into or out of kernel memory
  in bounded chunks. It never dereferences an unchecked user pointer.
- Every SQE is copied once into private memory before decoding (ADR-0018), so a
  racing producer cannot change the validated operation. Reserved fields,
  opcodes, handles, registered-buffer indices, and lengths are all checked.
- A full CQ increments `cq_overflow`; it never writes past the ring.
- An asynchronous operation holds an `Arc` to the resolved object and to the
  process, so dropping the handle or killing the process cannot free memory under
  a worker. A process exit cancels every pending operation before its address
  space is torn down.
- The pending budget is per ring (default 256) and global (16384); exhaustion
  returns an immediate `-EAGAIN` completion instead of dropping the submission.

## Tests

`cargo xtask qtest --case normal` verifies:

- two synthetic processes ping-pong 64 messages through real handle tables
  (`QTEST: channel ok`);
- a VMO handle moves with attenuation and disappears from the sender
  (`QTEST: channel transfer ok`);
- dropping one endpoint wakes a receiver blocked in `recv`
  (`QTEST: channel close ok`);
- a blocked signal waiter is woken and a finite wait times out
  (`QTEST: signal ok`);
- three futex waiters are released in two wake calls (`QTEST: futex ok`);
- the ring decodes a batch in order, survives an extended malformed-SQE corpus,
  counts completion-queue overflow, completes a timeout from the timer without a
  sleeper, cancels a pending operation, runs a linked chain and a failing chain,
  runs 10 000 concurrent timers, destroys a ring with operations in flight, pins
  and releases a registered buffer, and hands the submission queue to a poll
  thread (`QTEST: ring ok`, `ring malformed ok`, `ring overflow ok`,
  `ring async ok`, `ring cancel ok`, `ring link ok`, `ring pending ok`,
  `ring teardown ok`, `ring register ok`, `ring sqpoll ok`);
- `wait_many` covers signals, channels, and timeout (`QTEST: wait_many ok`);
- PID 1 exercises the ring-3 syscall wrappers, including a mapped VMO, a
  physical-address futex, a producer/consumer ring stress, and the benchmark
  (`QTEST: ipc ok`, `QTEST: ring ok`, `QTEST: bench ...`).

`cargo xtask loom` model-checks the SPSC publication protocol, the CQ overflow
counter, the cancel-versus-complete race, and a two-producer completion stash. `centaur-ipc` and `centaur-ring` also have host unit and
property tests.

### Benchmark

`cargo xtask bench` measures the ring with the methodology of ADR-0030 (KVM, one
vCPU, median of three boots). NOP and page-cache numbers are per operation:

| Path | ns/op | relative to a `nop` syscall |
| --- | ---: | ---: |
| `nop` syscall | 90 | 1.00 |
| ring NOP, batch 1 | 378 | 4.2x |
| ring NOP, batch 32 | 42 | **0.47x** |
| ring NOP, batch 128 | 47 | **0.52x** |
| ring NOP with SQ-poll | 6144 | 68x |
| 4 KiB page-cache read, `read` | 6098 | — |
| 4 KiB page-cache read, ring | 9838 | 1.6x slower |

Across six boots the batch-32 cost stayed between 33 and 47 ns while the syscall
baseline moved between 54 and 126 ns, so the ratio ranged from 0.31 to 0.78 with a
median near 0.5. The phase goal — under half a syscall per operation at batch 32 —
is met in most runs and missed in the worst ones; the spread is host noise on a
loaded machine, not a different code path. Batch 128 is not faster than batch 32
because its working set (an 8 KiB submission queue, a 4 KiB completion queue, and
the reused copy buffer) no longer shares the same cache lines.

Where the ring does **not** win, measured rather than guessed:

- **Batch 1 (378 ns, 4.2x a syscall).** One SQE pays a system call *and* the
  shared-memory write, the decode, and the completion, so a single operation is
  strictly worse than the syscall it replaces. The ring only pays off with
  several operations in flight.
- **A single latency-bound 4 KiB page-cache read (9.8 us against 6.1 us).** The
  read goes to a worker, which costs a scheduling hop; the synchronous `read`
  copies on the caller. The ring wins on in-flight depth, not on one read.
- **SQ-poll on one vCPU (6.1 us/op).** The poll thread is the only consumer of
  the submission queue and must yield to the producer on the same CPU, so the
  producer spends its time waiting for queue room. SQ-poll is designed for a
  spare CPU; this measurement shows what it costs without one.
- **A workload whose operations all complete inline.** Every operation pays
  admission, so the ring is a more expensive syscall plus bookkeeping.

The echo-server comparison from the phase plan (10 000 connections, ring versus
one thread per connection) is **not measured**: the kernel caps sockets at 32
(16 per process) and threads at 32 per process, so neither side of that
comparison exists yet. Raising those limits and generating load from a second
process is follow-up work, and this section will say so until it is done.
