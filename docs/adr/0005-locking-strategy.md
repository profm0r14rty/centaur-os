# 5. Locking strategy

- Status: accepted
- Date: 2026-11-27

## Context

Phase 1 introduces global state shared between foreground code and, later,
interrupt handlers: the console, the logger sink, and the framebuffer. The
kernel runs on one CPU today but must not encode that assumption into the lock
API. It also cannot allocate, so locks must be `const`-constructible statics.

## Decision

Use two small primitives from `crates/centaur-lock`:

### `SpinLock<T>`

A test-and-test-and-set lock built on `AtomicBool`.

- Contenders spin on a relaxed load while the lock is visibly held and issue
  the architecture pause hint (`core::hint::spin_loop`) on every iteration.
- Acquisition is a `compare_exchange_weak` with `Acquire` ordering; release is
  a `Release` store.
- The RAII guard implements `Deref`/`DerefMut` and releases on drop. It is
  `!Send`: a guard must not migrate to another CPU.
- The lock is used only where the critical section cannot be entered from an
  interrupt handler on the same CPU.

### `IrqSpinLock<T>`

A wrapper that saves RFLAGS, executes `cli`, takes the inner `SpinLock`, and on
drop releases the inner lock *before* restoring the saved RFLAGS.

- Saving and restoring the exact prior flag word makes nesting correct and
  preserves callers that already had interrupts disabled.
- Releasing before `popfq` prevents an interrupt handler from waking up and
  spinning on a lock the interrupted context still owns.
- `try_lock` disables interrupts, attempts the inner lock once, and restores the
  flags immediately if the lock is busy.

Global mutable state is stored in `IrqSpinLock<Option<T>>` statics. There is no
`static mut`, no `unsafe` access outside the guards, and no lock allocation.

## IRQ rules

- Code that may run in an interrupt handler must use `IrqSpinLock`.
- Code that takes an `IrqSpinLock` may not call arbitrary or blocking code, log
  recursively, or take another lock of the same type on the same CPU.
- A lock guard must be dropped before returning to a context that can be
  interrupted.
- The panic path never spins: it uses `try_lock` and falls back to raw serial.
  A panic inside the console path therefore cannot deadlock the machine.

## Consequences

- Interrupt-safe access to the console and framebuffer without a scheduler or
  per-CPU data structures.
- Critical sections are short by construction; Phase 1 has no long-running
  work under a lock.
- On a future SMP kernel these locks remain correct as mutual exclusion, but
  the `IrqSpinLock` guard's `!Send` marker and the single-CPU panic fallback
  will need revisiting when per-CPU interrupt state and cross-CPU panic stops
  exist.
