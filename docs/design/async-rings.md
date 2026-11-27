# Asynchronous submission and completion rings — design

- Status: **accepted and implemented** (MG 8.2 / 8.3)
- Date: 2026-11-28

## Goals

1. One shared-memory object per ring with two lock-free SPSC queues: a
   submission queue (SQ) and a completion queue (CQ).
2. A 64-byte submission entry (SQE) and a 16-byte completion entry (CQE) with a
   stable, little-endian wire layout.
3. Explicit acquire/release ordering on `sq_tail`, `sq_head`, `cq_tail`, and
   `cq_head`; the producer never reads a slot the consumer owns and vice versa.
4. The kernel copies each SQE **once** into private memory before decoding it.
   Every handle, buffer, and length is validated from the private copy.
5. A full CQ increments an overflow counter and drops the completion; it never
   writes past the ring.
6. Registered buffers are validated and pinned once.
7. Host tests for layout/index math, loom tests for the index protocol, and a
   malformed-SQE corpus that must never panic the kernel.

Out of scope for the first cut (explicitly deferred): a kernel SQ-poll thread,
multishot operations, linked SQEs, and `IORING_REGISTER_FILES`.

## ABI

### `ring_setup`

```
ring_setup(sq_entries: u64, cq_entries: u64, flags: u64, out: *mut RingSetup) -> 0 | -errno
```

`RingSetup` is `repr(C)`, 48 bytes, written once to `out`:

```c
struct RingSetup {
    uint64_t handle;      // KIND_RING capability
    uint64_t base;        // user virtual base of the mapped ring
    uint32_t sq_entries;  // power of two
    uint32_t cq_entries;  // power of two, >= sq_entries
    uint32_t sq_offset;   // byte offset from base
    uint32_t cq_offset;   // byte offset from base
    uint32_t header_offset; // 0 today
    uint32_t flags;
};
```

Limits: `sq_entries` in `1..=4096`, power of two; `cq_entries` in
`sq_entries..=16384`, power of two. `flags` must be zero for now. The ring VMO
is at most 1 MiB. The kernel picks a free user address from a small bump
allocator at `0x3000_0000` and maps the ring VMO there; a collision returns
`ENOMEM`.

### Ring header (first 64 bytes of the mapping)

```c
struct RingHeader {
    _Atomic uint32_t sq_head;      // consumer-owned, kernel writes
    _Atomic uint32_t sq_tail;      // producer-owned, user writes
    _Atomic uint32_t cq_head;      // consumer-owned, user writes
    _Atomic uint32_t cq_tail;      // producer-owned, kernel writes
    _Atomic uint64_t sq_dropped;   // SQEs the kernel refused before execution
    _Atomic uint64_t cq_overflow;  // completions dropped because CQ was full
    _Atomic uint32_t flags;
    _Atomic uint32_t reserved;
};
```

All four indices are free-running `u32` counters, masked with
`entries - 1` to address a slot. The kernel rejects a `ring_enter` whose
`to_submit` exceeds `sq_tail - sq_head`.

### SQE (64 bytes)

| Offset | Field | Meaning |
| --- | --- | --- |
| 0 | `opcode: u8` | see below |
| 1 | `flags: u8` | opcode-specific bits |
| 2 | `handle_flags: u16` | high bits reserved, must be zero |
| 4 | `handle: u32` | reserved for future small handles; zero today |
| 8 | `user_data: u64` | returned verbatim in the CQE |
| 16 | `handle: u64` | capability handle for handle-bearing opcodes |
| 24 | `addr: u64` | user buffer address / futex address |
| 32 | `len: u32` | buffer length or expected futex value |
| 36 | `buf_index: u16` | registered-buffer index, `0xFFFF` = none |
| 38 | `reserved: u16` | must be zero |
| 40 | `offset: u64` | file/VMO offset, timeout ns, or handle-array pointer |
| 48 | `reserved2: u64` | must be zero |
| 56 | `reserved3: u64` | must be zero |

The exact field split can move during implementation as long as the total stays
64 bytes and every reserved field is validated as zero.

### CQE (16 bytes)

| Offset | Field | Meaning |
| --- | --- | --- |
| 0 | `user_data: u64` | copied from the SQE |
| 8 | `result: i32` | bytes transferred, `0`, or `-errno` |
| 12 | `flags: u32` | `CQE_OVERFLOW` if this completion was dropped |

`CQE_OVERFLOW` is never written into the ring (there is no room); it is a
diagnostic bit reserved for a future side buffer. The overflow counter is the
authoritative signal.

### Opcodes

| Value | Name | `handle` | `addr` / `len` | `offset` |
| --- | --- | --- | --- | --- |
| 0 | `NOP` | — | — | — |
| 1 | `READ` | file or VMO (`READ`) | destination / length | byte offset |
| 2 | `WRITE` | file or VMO (`WRITE`) | source / length | byte offset |
| 3 | `CHANNEL_SEND` | channel end (`WRITE`) | payload / length | user pointer to `ChannelHandle[]`; count in flags bits 8..11 |
| 4 | `CHANNEL_RECV` | channel end (`READ`) | destination / length | user pointer for received handles; count in flags bits 8..11 |
| 5 | `TIMEOUT` | — | — | duration in nanoseconds |
| 6 | `FUTEX_WAIT` | — | futex address / expected value | timeout in nanoseconds |
| 7 | `WAIT_SIGNAL` | signal (`WAIT`) | — | timeout in nanoseconds |

Per-op buffer lengths are capped at 1 MiB so a single SQE cannot monopolise the
CPU. `CHANNEL_SEND`/`CHANNEL_RECV` reuse the Phase 8.1 move/attenuate rules; the
kernel copies the `ChannelHandle` array once into private memory.

## Kernel object

```rust
struct Ring {
    vmo: Arc<Vmo>,          // header + SQ + CQ, contiguous frames
    base: PhysAddr,
    sq_entries: u32,
    cq_entries: u32,
    sq_offset: u64,
    cq_offset: u64,
    user_base: u64,
    waiters: IrqSpinLock<WaitQueueState>,
    inflight: AtomicU32,
    registered: IrqSpinLock<Vec<RegisteredBuffer>>,
    overflow: AtomicU64,
}
```

`KernelObject::Ring(Arc<Ring>)`, `KIND_RING = 7`, rights
`READ|WRITE|MAP|WAIT|DUP|TRANSFER`. The ring handle is separate from the VMO
handle, so a process can transfer the ring without transferring the raw mapping
(and vice versa).

The kernel reaches the header and entries through the VMO's direct-map base.
The header fields are accessed as `AtomicU32`/`AtomicU64` references at aligned
direct-map addresses; no user pointer is dereferenced after the one SQE copy.

## `ring_enter`

```
ring_enter(handle, to_submit, min_complete, flags) -> submitted | -errno
```

1. Resolve the ring handle with `READ|WRITE`; reject unknown `flags`.
2. Load `sq_tail` with `Acquire`. Validate `to_submit <= sq_tail - sq_head`.
3. For each SQE: copy 64 bytes from the SQ slot to a kernel `[u8; 64]`, then
   decode. Advance the local head. A malformed SQE still produces a CQE with
   `-EINVAL`/`-EBADF`/`-EFAULT`; it never stops the batch.
4. Execute the op synchronously. `TIMEOUT`, `FUTEX_WAIT`, and `WAIT_SIGNAL`
   block the calling thread on the existing timer wheel/futex/signal paths.
5. Publish `sq_head` with `Release` after the batch is copied, and store each
   CQE before publishing `cq_tail` with `Release`.
6. `min_complete` is the number of completions this call must produce before it
   returns. It must be `<= to_submit`; otherwise `EINVAL`. Because execution is
   synchronous, this is normally satisfied by the batch, but the ring wait
   queue is wired so a future asynchronous worker can use it unchanged.
7. Return the number of SQEs copied. `sq_dropped` counts SQEs the kernel could
   not even copy.

A full CQ increments `cq_overflow` and drops the completion; `cq_tail` is not
advanced. Userland detects loss by comparing `cq_overflow` and by the gap
between `cq_tail` and `cq_head`.

## Registered buffers

New syscall:

```
ring_register(handle, buffers: *const RingBuffer, count: u64) -> 0 | -errno
struct RingBuffer { addr: u64, len: u64 }   // 16 bytes, page-aligned
```

1. Copy the whole descriptor array once into kernel memory.
2. For each range, validate canonical user addresses, page alignment, length
   bound (1 MiB), and that every page is mapped.
3. Pin the range in the owning `AddressSpace` (a new `pinned` interval set).
   `unmap`/`vmo_unmap` returns `EBUSY` while a range overlaps a pin.
4. Store `(addr, len)` in the ring. An SQE with `buf_index != 0xFFFF` selects
   one; the kernel uses its recorded address/length and ignores `addr`/`len`
   (which must be zero).
5. Registration is per ring handle and is released when the ring object drops.

Pinning is at VMA granularity. It prevents unmap/remap while registered, so the
validated range cannot become a different mapping underneath the kernel. The
copies still use the exception-table path, so a racing `mprotect` cannot cause
kernel memory corruption.

## Ordering model

```
producer (user)                         consumer (kernel)
  write SQE slot
  sq_tail.store(Release)
                                    sq_tail.load(Acquire)
                                    copy one SQE into private memory
                                    ... execute ...
                                    write CQE slot
                                    cq_tail.store(Release)
  sq_head.load(Acquire)  <--------- sq_head.store(Release)

  cq_tail.load(Acquire)  <--------- cq_tail.store(Release)
  read CQE slot
  cq_head.store(Release)
```

The SQ is SPSC: only user writes `sq_tail`, only the kernel writes `sq_head`.
The CQ is SPSC in the other direction. The release/acquire pairs make slot data
visible before the index that publishes it, and prevent the producer from
overwriting a slot before the consumer has released it.

## `centaur-ring` crate

`crates/centaur-ring` is `no_std` and has no kernel dependencies:

- `layout`: entry sizes, header offsets, power-of-two validation, VMO size.
- `sqe`/`cqe`: `encode`/`decode` with little-endian fields and a
  `DecodeError` for unknown opcodes/reserved bits; property tests ensure
  `decode(encode(x)) == x` for valid values and malformed bytes never panic.
- `index`: `used(head, tail)`, `slot(index, mask)`, and full/empty predicates;
  property tests for wraparound at `u32::MAX`.
- `loom_model` (`#[cfg(loom)]`): a `loom`-checked SPSC queue with
  `loom::sync::atomic::AtomicUsize` indices and `loom::cell::UnsafeCell<[u8; 64]>`
  slots. Tests:
  - one producer / one consumer transfer 1024 SQEs with no loss or duplication;
  - a consumer that never advances `cq_head` forces overflow, and the counter
    increments exactly once per dropped CQE;
  - two producers are rejected by the API (compile-time or runtime), so the
    model documents the SPSC invariant.

`xtask loom` gains a second command:
`cargo test -p centaur-ring --lib loom --cfg loom` with `RUSTFLAGS=--cfg loom`.

## Kernel tests

`kernel/src/ring.rs::self_test()` runs after the Phase 8.1 self-tests:

1. **Ordering stress.** Create a ring, spawn a producer kernel thread that
   writes 4096 NOP SQEs with increasing `user_data`, and call `ring_enter` from
   the boot thread in batches of 1, 7, and 32. Verify CQ order, no duplicates,
   and `cq_overflow == 0`.
2. **Malformed corpus.** Write SQEs with: unknown opcode, zero handle, stale
   handle, handle without the required right, non-canonical address, address in
   the kernel half, length `u32::MAX`, unaligned registered-buffer index, and
   `buf_index == 0xFFFF` with a bad address. Every one must produce a negative
   CQE and the kernel must continue. The test compares against an expected
   errno table.
3. **Full CQ.** Use a tiny CQ, submit more NOPs than it can hold without
   advancing `cq_head`, and verify `cq_overflow` and that no slot outside the
   ring changed (guard bytes around the VMO).
4. **Registered buffers.** Register a range, verify `vmo_unmap` of that range is
   `EBUSY`, submit a `READ` with the registered index, then drop the ring and
   verify the range can be unmapped again.

The userland test in `init` creates a ring, spawns a producer thread via
`thread_create`, submits 10,000 NOPs in batches, and prints
`QTEST: ring ok entries=... overflow=0`.

## Benchmark (MG 8.3)

Add `Syscall::Nop = 37` (no-op) for the synchronous baseline. In `init`:

- 1,000,000 `nop` syscalls, timed with `rdtsc`.
- 1,000,000 NOP SQEs through `ring_enter` in batches of 1, 32, and 128.
- Print `QTEST: bench sync=<cycles/op> ring1=... ring32=... ring128=...`.

## Files (proposed)

```
crates/centaur-ring/{Cargo.toml,src/lib.rs,src/layout.rs,src/sqe.rs,src/cqe.rs,src/index.rs,src/loom_model.rs}
crates/centaur-abi/src/lib.rs          # RingSetup, SQE/CQE constants, syscalls 37-39
kernel/src/ring.rs                     # ring object, setup/enter/register, self-tests
kernel/src/kobject.rs                  # KIND_RING
kernel/src/mm/address_space.rs         # pin/unpin intervals, EBUSY on unmap
kernel/src/syscall.rs                  # ring_setup/ring_enter/ring_register/nop
kernel/src/main.rs                     # module + self-test wiring
userland/centaurlib/src/lib.rs         # wrappers
userland/init/src/main.rs              # ring stress + benchmark
xtask/src/main.rs                      # loom step + qtest markers
docs/src/ipc.md                        # rings section + sequence diagrams
docs/adr/0017-async-ring-design.md
docs/adr/0018-sqe-no-toctou.md
```

## Open decisions for approval

All four decisions were approved as proposed:

1. **Synchronous `ring_enter` first.** Implemented. `min_complete` is validated
   against `to_submit`; the wait-queue plumbing is deferred with the SQ-poll
   thread.
2. **Ring address allocation.** Implemented as a bump allocator starting at
   `0x3000_0000`; a collision retries the next range.
3. **`ring_register` as a fourth syscall.** Implemented (syscall 39).
4. **CQ overflow visibility.** Implemented as the `cq_overflow` header counter.

## Implementation notes

- `centaur-ring` provides the layout, SQE/CQE codecs, index math, and the loom
  SPSC/overflow models.
- The kernel copies and executes one SQE at a time, so the live private scratch
  is one 64-byte entry.
- Registered-buffer pins live in `AddressSpace` until explicitly unpinned or the
  space is destroyed; `unmap`/`vmo_unmap` returns `EBUSY` on an overlap.
- `wait_many` polls at 1 ms. This is documented as a first implementation; the
  syscall ABI is unchanged by a later waiter-registration version.
- The benchmark uses `Syscall::Nop` (40) and ring NOP batches; the qtest output
  records cycles per op for batches 1, 32, and 128.
