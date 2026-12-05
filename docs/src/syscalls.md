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

The complete numeric table is generated from `centaur-abi` and lives in the
[Syscall reference](./syscall-reference.md). The reference also lists error
values, object kinds, capability rights, open flags, trace operations, info
kinds, and ring opcodes.

The dispatcher rejects an unknown number with `ENOSYS`. Every handler returns
`Result<u64, Error>`; the wrapper encodes it as `0` or `-errno`.

Unknown numbers return `-ENOSYS`.

### ABI version handshake

`info(INFO_ABI_VERSION, 0, buf, 4)` returns the kernel's `ABI_VERSION` as a
little-endian `u32`. `centaurlib` calls it before `user_main` and exits with
status 126 and a `fatal: ABI mismatch` message when the kernel and userland
disagree, instead of misinterpreting a syscall number or jumping to a null
handler. `cargo xtask check` also verifies that the kernel and userland ELFs
carry the same `centaur-abi-v<N>` tag emitted by `centaur-abi`.

### Capability denials

A request that is well-formed but not authorised returns `ECAPDENIED`
(errno 1000), never `EINVAL`. This covers a missing capability right, a net
scope rule, a spawn allowlist entry, and a filesystem permission. Tools print
`permission denied by policy: <rule>` so a policy denial is distinguishable
from a malformed argument.

### Threads

`thread_create(entry, affinity_mask, return_to)` creates a thread that starts
at `entry` with `return_to` as its initial return address. Userland passes its
`thread_exit` trampoline, so a thread entry that returns exits cleanly instead
of popping the old `argc` word (zero) and faulting at address zero. A zero
`affinity_mask` allows every online CPU; a non-empty mask is intersected with
the online set.


`proc_spawn(vmo, spawn_info, len)` takes an ABI `SpawnInfo` record with pointers
to a capability-transfer array, NUL-separated arguments, NUL-separated
environment entries, and an optional output process handle. The kernel copies
every buffer before use. ABI v9 changed this call from the v8
`(vmo, caps_ptr, caps_len)` form.

`info(kind, argument, buffer, len)` writes one record: `INFO_UPTIME_NS` (u64),
`INFO_WALLCLOCK` (`WallClock`), `INFO_MEMORY` (`MemoryInfo`), `INFO_PROCESS`
(`ProcessInfo` + name), `INFO_VERSION` (text), `INFO_ABI_VERSION` (u32),
`INFO_CONSOLE_SET` (PID-1 console sink mask), or `INFO_PROCESS_COUNT` (the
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

`pipe_create(out)` writes `[read, write]` handles to the 16-byte user buffer.
The read end carries `READ|DUP|TRANSFER`; the write end carries
`WRITE|DUP|TRANSFER`. `read(handle, buffer, len, flags)` and
`write(handle, buffer, len, flags)` accept either a file or a pipe; `flags`
must be zero today. A pipe read returns one available chunk (at most 4 KiB) and
zero at EOF; a pipe write blocks while the ring is full and returns `EPIPE`
after the last read end closes. See [IPC](./ipc.md#pipes-and-structured-streams).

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

`ring_setup(sq_entries, cq_entries, flags, out, pending_cap)` validates the
geometry (power-of-two counts, `cq_entries >= sq_entries`), creates a VMO-backed
ring, maps it writable, and writes a 40-byte `RingSetup` (`handle`, `base`,
`sq_entries`, `cq_entries`, `sq_offset`, `cq_offset`, `header_offset`, `flags`).
`flags` is a feature mask on return. `pending_cap` bounds concurrent pending
operations for the ring (0 = 256, maximum 16384). `RING_SETUP_SQPOLL` also needs
a `RingPoll` grant handle in the last argument, which the call consumes.

`ring_enter(handle, to_submit, min_complete, flags)` copies each 64-byte SQE into
private memory before decoding, validates the opcode/handle/rights/buffer, and
either completes the operation or turns it into a kernel-owned pending
operation. It returns the number submitted; `min_complete` (when non-zero) makes
it wait for that many completions afterwards. `RING_ENTER_WAKE` rings the
SQ-poll doorbell. Ring opcodes are `NOP`, `READ`, `WRITE`, `CHANNEL_SEND`,
`CHANNEL_RECV`, `TIMEOUT`, `FUTEX_WAIT`, `WAIT_SIGNAL`, the four socket
operations, `CANCEL`, and `LINK_TIMEOUT`. A full CQ counts the loss in the
header's overflow counter instead of overwriting memory.

`ring_wait(handle, min_complete, timeout_ns, flags)` blocks until that many
completions are readable (zero means "any") with a nanosecond deadline, and
returns how many are readable.

`ring_register(handle, kind, items, count)` copies the item array once and
registers pinned buffers (kind 0) or fixed files (kind 1), or releases either
table (kinds 2 and 3). Registered buffers are pinned, so `vmo_unmap`/`unmap`
returns `EBUSY` while they are registered, and so does a permission change.

`ring_poll_acquire()` (PID 1 only) creates one `RingPoll` grant: the right to
give one ring a submission-queue poll thread.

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

## Capabilities and policy (ABI v12)

Four calls were appended for Phase R5:

- `rename(old_dir, old_path, old_len, new_dir, new_path, new_len)` moves an
  entry. Both directory handles must grant `WRITE`; each path is resolved under
  its own capability, so neither can escape.
- `link(...)` creates a hard link with the same two-directory authorisation.
  Directories are never hard-linked.
- `cap_revoke(handle)` invalidates the handle and every capability delegated
  from it, including copies moved over a channel or inherited by a child
  process. Revoked handles return `EBADF`.
- `spawn_acquire(root, programs, len)` creates a `Spawn` capability for PID 1.
  `proc_spawn` requires one for every non-PID-1 caller and checks the requested
  program path before loading the VMO.

`NetAcquire` now accepts optional remote and listen strings, producing a
scoped `Net` capability. `ProcSpawn` gained `spawn_cap`, `program`, and
`program_len` fields at the end of `SpawnInfo`; the ABI version was 12.

## Pipes and structured streams (ABI v13)

`pipe_create(out)` (68) creates a byte-stream pipe and writes both capability
handles. `read`/`write` gained a `flags` argument (zero in v13) and accept a
pipe handle as well as a file. A process's pipe ends close when its last thread
retires, so a reader observes EOF without the writer being reaped first. The
wire format and `CENTAUR_STD*` convention are described in
[IPC](./ipc.md#pipes-and-structured-streams) and
[ADR-0038](./../adr/0038-pipe-objects-and-stream-negotiation.md).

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
