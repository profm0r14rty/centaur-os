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

Unknown numbers return `-ENOSYS`.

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
`QTEST: cap ok` and `QTEST: lifecycle ok`. The full `SYSCALL`→`SYSRET` round
trip is proven by PID 1 printing `hello from userland` and exiting with status
`0`.
