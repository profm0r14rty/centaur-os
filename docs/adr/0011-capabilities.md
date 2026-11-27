# ADR-0011: Capabilities instead of POSIX ambient authority

- Status: accepted
- Date: 2026-11-27
- Phase: 5

## Context

Phase 5 adds user processes and inter-process operations (`proc_spawn`,
`wait`, `kill`). A POSIX-style model grants authority implicitly: a process
can signal, wait on, or inspect any process whose pid it knows, and a pid is
just a guessable integer. That makes privilege accidental, and makes it hard to
state or test what a child process may do.

The project rules call for correctness over cleverness and for pure,
host-testable logic where possible. The capability model is the standard
answer to ambient authority: an operation is authorised if, and only if, the
caller presents a handle that grants the relevant right.

## Decision

Use a **capability model**:

- A [`Handle`] is an `(index, generation)` pair, so a stale handle can never
  alias a later object in a reused slot.
- A [`Rights`] bitmask (`READ`, `WRITE`, `MAP`, `DUP`, `TRANSFER`, `WAIT`,
  `SIGNAL`, `KILL`, …) is attached to every handle.
- A per-process [`HandleTable`] stores `Arc<KernelObject>` values; the concrete
  object enum lives in the kernel while the table, rights, and handle logic
  live in the host-tested `centaur-cap` crate.
- **Rights can only decrease.** `dup`/`restrict` intersect the old rights with
  a mask, so there is no operation that grants a right a handle lacks.
- `proc_spawn` gives the child *only* the capabilities its parent listed, each
  attenuated; there is no ambient authority.
- `wait` and `kill` take a process handle and check `WAIT`/`KILL`, never a raw
  pid.

`getpid` returns a process's own pid purely as an identifier; it is not a
capability and cannot be used to act on another process.

## Consequences

- The two security-critical invariants (no rights increase, no stale-handle
  aliasing) are stated in code and checked by a proptest in `centaur-cap`.
- Adding an object kind (channel, file, socket) means adding a `KernelObject`
  variant and the syscalls that create handles to it; the handle table and
  rights logic are unchanged.
- The handle table and rights are host-testable; only the `Arc<KernelObject>`
  instantiation is kernel-specific.
- `wait` and `kill` are expressed as capabilities, so future work (transferring
  a `KILL` handle to a supervisor process) requires no new kernel mechanism,
  only a `TRANSFER` operation.
