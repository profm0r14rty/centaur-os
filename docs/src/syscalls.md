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

Unknown numbers return `-ENOSYS`.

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
