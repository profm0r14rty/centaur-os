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
completion queue (CQ). `ring_setup` validates the geometry, maps the ring into
the caller, and returns a `KIND_RING` handle plus a `RingSetup` record with the
base address and offsets.

```
user (producer)                         kernel (consumer)
  write SQE slot                          sq_tail.load(Acquire)
  sq_tail.store(Release)  ------------>   copy one SQE to private memory
                                          decode + validate + execute
  sq_head.load(Acquire)   <------------   sq_head.store(Release)
                                          write CQE slot
                                          cq_tail.store(Release)
  cq_tail.load(Acquire)   <------------
  read CQE slot
  cq_head.store(Release)  ------------>   (next batch)
```

The four indices are free-running `u32` counters masked by the queue size. The
release/acquire pairs make the slot data visible before its index. The SQ is
single-producer/single-consumer: only userland writes `sq_tail`, only the kernel
writes `sq_head`; the CQ is the mirror image. `centaur-ring` has a loom model of
this protocol.

The SQE is 64 bytes:

| Offset | Field |
| --- | --- |
| 0 | opcode (u8) |
| 1 | flags (u8) |
| 2 | reserved (u16) |
| 4 | registered-buffer index (u16, `0xFFFF` = none) |
| 6 | channel handle count (u8) |
| 7 | reserved (u8) |
| 8 | user_data (u64) |
| 16 | capability handle (u64) |
| 24 | buffer/futex address (u64) |
| 32 | length or expected futex value (u32) |
| 36 | reserved (u32) |
| 40 | offset / timeout / handle-array pointer (u64) |
| 48 | reserved (16 bytes) |

The CQE is 16 bytes: `user_data` (u64), `result` (i32, bytes or negative
errno), and `flags` (u32). A full CQ increments the header's `cq_overflow`
counter and drops the completion; the tail never advances past the ring.

`ring_enter(handle, to_submit, min_complete, flags)` copies each SQE once into
private memory before decoding, so a concurrent write cannot change the
operation. It validates the opcode, every handle and right, every buffer range
(1 MiB maximum), and any registered-buffer index. `min_complete` must not exceed
`to_submit`. Execution is synchronous in the first implementation.

Opcodes are `NOP`, `READ`, `WRITE`, `CHANNEL_SEND`, `CHANNEL_RECV`, `TIMEOUT`,
`FUTEX_WAIT`, and `WAIT_SIGNAL`. Channel opcodes use the same move/attenuate
rules as the synchronous calls.

Registered buffers are set up by `ring_register` with page-aligned
`RingBuffer { addr, len }` descriptors. Every page is validated once and the
range is pinned in the address space; `unmap`/`vmo_unmap` returns `EBUSY` until
the range is released. An SQE with `buf_index != 0xFFFF` must leave `addr` and
`len` zero.

### `wait_many`

`wait_many(handles, count, mask, timeout_ns)` returns the index of the first
ready object selected by `mask` (zero selects every handle). It covers signals
(a set event), channel ends (a queued message or a closed peer), and rings (an
unread completion). The first implementation polls at 1 ms; the ABI is
independent of that choice.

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
- the ring decodes a batch in order, survives a malformed-SQE corpus, counts CQ
  overflow, and pins a registered buffer (`QTEST: ring ok`,
  `ring malformed ok`, `ring overflow ok`, `ring register ok`);
- `wait_many` covers signals, channels, and timeout (`QTEST: wait_many ok`);
- PID 1 exercises the ring-3 syscall wrappers, including a mapped VMO, a
  physical-address futex, a producer/consumer ring stress, and the benchmark
  (`QTEST: ipc ok`, `QTEST: ring ok`, `QTEST: bench ...`).

`cargo xtask loom` model-checks the SPSC publication protocol and the CQ
overflow counter. `centaur-ipc` and `centaur-ring` also have host unit and
property tests.

### Benchmark

`QTEST: bench sync=... ring1=... ring32=... ring128=...` prints cycles per NOP
for one million synchronous `nop` syscalls and for ring batches of 1, 32, and
128. The numbers are TCG-dependent; the relative shape is what matters. On the
reference qtest run the synchronous path was 787 cycles/op, and the ring
batches of 1, 32, and 128 were 4166, 1882, and 1589 cycles/op. The ring entry
also writes an SQE, drains a CQE, and exercises the shared-memory protocol,
and TCG makes the absolute numbers noisy.
