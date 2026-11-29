# System calls and ABI

This chapter describes the CentaurOS system-call interface: the calling
convention, the shared `centaur-abi` types, the `SYSCALL`/`SYSRET` entry path,
and the current system-call set.

## Calling convention

A system call passes its number in `RAX` and up to six arguments in
`RDI`, `RSI`, `RDX`, `R10`, `R8`, `R9` (the System V order, with `RCX`
replaced by `R10` because the CPU clobbers `RCX` during `SYSCALL`). The result
is returned in `RAX` as a signed `i64`:

- a non-negative value is a success payload (for example a byte count, a pid,
  or a new handle);
- a negative value is `-errno` (see `centaur_abi::Error`).

`RCX` and `R11` are clobbered; every other register is preserved.

The kernel and userland share `crates/centaur-abi`, which defines the syscall
numbers, the error enum, and the `repr(C)` structs that cross the boundary
(`Timespec`, `CapTransfer`).

## Entry and exit

The kernel enables `EFER.SCE` and programs four MSRs at boot:

- `STAR = (0x10 << 48) | (0x08 << 32)` — kernel CS `0x08` on `SYSCALL`, and a
  user base of `0x10` so `SYSRET` yields CS `0x23` and SS `0x1B`;
- `LSTAR = syscall_entry`;
- `SFMASK = 0x40700` — clears `TF`, `IF`, `DF`, and `AC` on entry.

The assembly entry (`kernel/src/arch/syscall.s`) swaps to the kernel `GS`
(`swapgs`), stashes the user `RSP` in per-CPU scratch, switches to the current
thread's kernel stack, builds the same `TrapFrame` the interrupt path uses, and
calls the Rust dispatcher. On return it restores the user context and exits
with `SYSRET` **only** when `RCX` is canonical in the low half; otherwise it
takes the `IRETQ` path. That guard closes the classic non-canonical-`SYSRET`
privilege-escalation bug.

## System calls

| Number | Name | Summary |
| --- | --- | --- |
| 0 | `debug_write` | Write a user buffer to the debug console |
| 1 | `exit` | Terminate the calling process |
| 2 | `yield` | Yield the CPU to the scheduler |
| 3 | `nanosleep` | Sleep for a `Timespec` duration |
| 4 | `getpid` | Return the process id |
| 5 | `cap_dup` | Duplicate a handle with attenuated rights |
| 6 | `cap_drop` | Drop a handle |
| 7 | `cap_info` | Query a handle's kind and rights |
| 8 | `proc_spawn` | Spawn a child from a VMO with a capability set |
| 9 | `wait` | Wait for a child and return its exit status |
| 10 | `kill` | Terminate a process (requires `KILL`) |
| 11 | `thread_create` | Create a thread in the current process |
| 12 | `input_read` | Read keyboard/mouse events from an `Input` capability |
| 13 | `open_at` | Open a path relative to a directory capability |
| 14 | `read` | Read from a file capability |
| 15 | `write` | Write to a file capability |
| 16 | `seek` | Seek a file capability |
| 17 | `stat` | Read metadata through a file capability |
| 18 | `readdir` | Read one directory entry |
| 19 | `snapshot_create` | Create a CentaurFS snapshot |
| 20 | `snapshot_list` | List CentaurFS snapshots |
| 21 | `snapshot_rollback` | Roll CentaurFS back to a snapshot |
| 22 | `snapshot_delete` | Delete a CentaurFS snapshot |
| 23 | `channel_create` | Create a bidirectional channel and return both endpoints |
| 24 | `channel_send` | Send a payload and up to eight handles |
| 25 | `channel_recv` | Receive a payload and its handles |
| 26 | `signal_create` | Create a manual-reset signal/event |
| 27 | `signal_set` | Set a signal and wake every waiter |
| 28 | `signal_clear` | Clear a signal |
| 29 | `signal_wait` | Wait for a signal with a timeout |
| 30 | `wait_on` | Futex-style compare-and-wait |
| 31 | `wake` | Futex-style wake |
| 32 | `vmo_create` | Create a zeroed virtual memory object |
| 33 | `vmo_map` | Map a VMO range into the caller |
| 34 | `vmo_unmap` | Unmap a VMO range |
| 35 | `vmo_read` | Copy bytes out of a VMO |
| 36 | `vmo_write` | Copy bytes into a VMO |
| 37 | `ring_setup` | Create a ring and map its header/SQ/CQ |
| 38 | `ring_enter` | Submit SQEs and wait for completions |
| 39 | `ring_register` | Register pinned buffers with a ring |
| 40 | `nop` | No-op syscall used by the benchmark baseline |
| 41 | `wait_many` | Wait for one of several objects |
| 42 | `sync` | Flush dirty filesystem state |
| 43 | `shutdown` | Power off (PID 1 only) |
| 44 | `reboot` | Reset the machine (PID 1 only) |
| 45 | `info` | Query time, memory, processes, or the version |
| 46 | `mkdir` | Create a directory relative to a directory capability |
| 47 | `unlink` | Remove a file or empty directory |

Unknown numbers return `-ENOSYS`.

`proc_spawn(vmo, spawn_info, len)` takes an ABI `SpawnInfo` record with pointers
to a capability-transfer array, NUL-separated arguments, NUL-separated
environment entries, and an optional output process handle. The kernel copies
every buffer before use. ABI v9 changed this call from the v8
`(vmo, caps_ptr, caps_len)` form.

`info(kind, argument, buffer, len)` writes one record: `INFO_UPTIME_NS` (u64),
`INFO_WALLCLOCK` (`WallClock`), `INFO_MEMORY` (`MemoryInfo`), `INFO_PROCESS`
(`ProcessInfo` + name), `INFO_VERSION` (text), or `INFO_PROCESS_COUNT` (the
return value). `mkdir` and `unlink` resolve the final component relative to the
directory handle and require `WRITE`.

### Filesystem calls

`open_at(dir, path, len, flags, rights)` resolves `path` relative to the
directory capability `dir` and returns a new handle. A leading `/` is still
relative to `dir`; `..` may move back toward `dir` but never above it. Flags
are `OPEN_READ`, `OPEN_WRITE`, `OPEN_CREATE`, and `OPEN_DIRECTORY`. The new
handle's rights are the requested mask intersected with the directory's rights,
so a handle can never gain authority its parent lacks.

`read`, `write`, `seek`, `stat`, and `readdir` operate on a file capability.
`close` is `cap_drop`: dropping the last capability to a file releases it.
`stat` writes a 24-byte `FileStat` (`ino`, `size`, `kind`, `mode`). `readdir`
writes a 16-byte `DirEntryHeader` followed by the name and returns the next
cursor, or zero at end-of-directory. See the [Filesystems](./filesystems.md)
chapter for the object model and path rules.

### Snapshot calls

`snapshot_create(root, name, len)`, `snapshot_rollback(root, name, len)`, and
`snapshot_delete(root, name, len)` require the CentaurFS root handle with
`READ|WRITE`; `snapshot_list(root, buffer, len)` requires `READ`. Listing writes
one snapshot name per line and returns the byte count. These calls return
`ENOTSUP` when the root is the initramfs and `ENOENT` for an unknown snapshot.
See [CentaurFS](./centaurfs.md).

### Channels, signals, futexes, and VMOs

`channel_create(out)` writes two endpoint handles to the 16-byte user buffer.
`channel_send(end, data, len, handles, count, flags)` copies at most 4 KiB and
moves up to eight `ChannelHandle { handle, rights }` entries out of the sender's
table; each needs `TRANSFER`, and the receiver gets `old & rights`. `flags` is
`CHANNEL_NONBLOCK` to return `EAGAIN` instead of blocking. `channel_recv`
returns the payload length, or `0` after the peer has closed and the queue has
drained; `EPIPE` means the peer is gone while sending.

`signal_create` returns a manual-reset event. `signal_set` wakes every waiter
and leaves the event set; `signal_clear` clears it; `signal_wait(handle,
timeout_ns)` blocks until set or `ETIMEDOUT`, with `IPC_INFINITE` meaning
forever.

`wait_on(address, expected, timeout_ns)` reads a 32-bit word, returns `EAGAIN`
if it differs from `expected`, and otherwise blocks. `wake(address, n)` releases
the oldest `n` waiters (`u32::MAX` wakes all). The wait bucket is keyed by the
word's physical address, so a futex in a shared VMO works across processes.

`vmo_create(size, 0)` allocates zeroed, page-aligned memory. `vmo_map(handle,
address, offset, length, prot)` requires `MAP` plus `READ`/`WRITE` for the
requested protections; the address must be page-aligned and non-zero.
`vmo_unmap` only unmaps pages that the same VMO backs, `vmo_read` requires
`READ`, and `vmo_write` requires `WRITE`. Shared mappings are coherent because
both processes map the same physical frames.

### Rings and `wait_many`

`ring_setup(sq_entries, cq_entries, flags, out)` validates the geometry
(power-of-two counts, `cq_entries >= sq_entries`), creates a VMO-backed ring,
maps it writable, and writes a 40-byte `RingSetup` (`handle`, `base`,
`sq_entries`, `cq_entries`, `sq_offset`, `cq_offset`, `header_offset`, `flags`).

`ring_enter(handle, to_submit, min_complete, flags)` copies each 64-byte SQE
into private memory before decoding, validates the opcode/handle/rights/buffer,
executes it, and writes a 16-byte CQE. `min_complete` must not exceed
`to_submit`; execution is synchronous today. Ring opcodes are `NOP`, `READ`,
`WRITE`, `CHANNEL_SEND`, `CHANNEL_RECV`, `TIMEOUT`, `FUTEX_WAIT`, and
`WAIT_SIGNAL`. A full CQ increments the overflow counter in the header instead
of overwriting memory.

`ring_register(handle, buffers, count)` copies an array of
`RingBuffer { addr, len }` descriptors once, validates every page, and pins the
ranges so `vmo_unmap`/`unmap` returns `EBUSY` while they are registered.

`wait_many(handles, count, mask, timeout_ns)` returns the index of the first
ready signal, channel end, or ring selected by `mask` (zero selects all). It
returns `ETIMEDOUT` if nothing is ready in time.

`nop` returns zero and exists only for the synchronous-versus-ring benchmark.

### `input_read`

`input_read(handle, buffer, max_events)` copies up to `max_events` (clamped to
32) `InputEvent` structures from an `Input` capability handle. The handle must
have `READ`. A key event sets `kind = INPUT_EVENT_KEY`, `code` to the logical
key, and `flags` to `INPUT_FLAG_PRESSED` and/or `INPUT_FLAG_EXTENDED`. A mouse
event sets `kind = INPUT_EVENT_MOUSE`, `code` to the button bits, and `x`/`y`
to the signed movement. Each event is 24 bytes.

The kernel queue is bounded; if userland falls behind, the oldest events are
dropped and the queue's drop counter advances. A short read (fewer than
`max_events`) means the queue is empty at that moment.

## Tracing and crash records (ABI v11)

Three calls were appended for Hoofprint:

- `trace_acquire()` creates a `Trace` capability for PID 1. The handle carries
  `Rights::TRACE | DUP | TRANSFER`; no other process can grant itself tracing.
- `trace_ctl(handle, op, buffer, length)` requires `Rights::TRACE` and one of
  `TRACE_OP_ON`, `OFF`, `CLEAR`, `INFO`, `DUMP`, or `NAMES`. `DUMP` copies
  `TraceEvent` records (32 bytes each); `NAMES` copies `TraceName` entries
  (40 bytes each); `INFO` fills a 32-byte `TraceInfo`. A short dump buffer
  returns `EOVERFLOW` instead of a truncated sample.
- `crash_read(handle, buffer, length)` requires the same `RIGHT_TRACE` and
  copies the previous boot's crash record. It returns zero when no record
  exists.

The capability right is `RIGHT_TRACE` (`1 << 14`) and the object kind is
`KIND_TRACE` (10). The trace ring and Chrome encoder live in the host-testable
`centaur-trace` crate; see the Hoofprint chapter for the record layout and the
best-effort reader protocol.

### Error convention

The kernel returns a `Result<u64, Error>` from each handler and encodes it into
`RAX`. `Error` follows the conventional `errno` numbering, so `ENOSYS` is
`-38`, `EFAULT` is `-14`, `EPERM` is `-1`, and so on. A bad user pointer never
panics the kernel: the copy helpers return `EFAULT` through the exception
table.

## Kernel-side testing

`cargo xtask qtest` drives the dispatcher directly from the kernel with
synthetic frames: an unknown number returns `ENOSYS`, a bad pointer returns
`EFAULT`, and the capability and lifecycle handlers are exercised in
`QTEST: cap ok` and `QTEST: lifecycle ok`. The Phase 8.1 IPC paths add
`QTEST: channel ok`, `QTEST: signal ok`, and `QTEST: futex ok`, while PID 1
exercises the ring-3 wrappers and prints `QTEST: ipc ok`. The full
`SYSCALL`→`SYSRET` round trip is proven by PID 1 printing
`hello from userland` and exiting with status `0`.
