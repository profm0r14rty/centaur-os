# ADR-0051: A return trampoline for user thread entries

- Status: accepted
- Date: 2026-12-05

## Context

A new user thread is entered with `iretq` directly at the entry function. The
initial user stack was the process-stack layout, whose first word is `argc`
(zero). A thread entry that returned therefore popped zero and executed at
address zero: PID 12 (`fsstress`) died with `user pid 12 fault at 0x0
(rip 0x0, error 0x14)` and the `fsstress` completion marker was lost. The race
was present since R3; R4's extra scheduling work made the main thread lose it
reliably.

The kernel cannot know a userland `thread_exit` address by itself, and a global
entry table would need a per-thread index that a freshly entered thread cannot
read without an extra register convention.

## Decision

- `thread_create(entry, affinity_mask, return_to)` gains a third argument. The
  kernel builds a thread stack whose first word is `return_to` and whose `RSP`
  is 8 mod 16 on entry, matching the System V ABI.
- `centaurlib::thread::spawn_on` passes its `exit_trampoline`, which calls
  `thread_exit`; every direct `sys::thread_create` caller does the same.
- A zero `return_to` preserves the old stack layout for any external caller, but
  all in-tree callers use the trampoline.
- The `thread-ret` qtest runs a thread whose entry returns and requires the
  `QTEST: thread return ok` marker.

## Consequences

- The ABI version moves to 17. `centaurlib` checks `INFO_ABI_VERSION` before
  `user_main`, so a stale thread stack layout cannot be used silently.
- A thread entry that returns is now an orderly thread exit rather than a
  process-wide SIGSEGV.
- A caller that passes zero still gets the old (faulting) behaviour; the
  signature makes the contract explicit rather than relying on the stack.
