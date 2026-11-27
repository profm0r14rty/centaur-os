# Locking rules

Phase 4 adds sleeping synchronization primitives on top of the Phase 1 spin
locks. The rule of thumb is simple: **a spin lock may never be held across a
context switch**, and a sleeping primitive must be used whenever a thread may
have to wait for another thread to make progress.

## Primitive overview

| Primitive | Location | May block | Usable in IRQ context |
| --- | --- | --- | --- |
| `SpinLock<T>` | `centaur-lock` | no | only if no IRQ can re-enter it |
| `IrqSpinLock<T>` | `centaur-lock` | no | yes |
| `TicketLock<T>` | `centaur-lock` | no | only if IRQ-safe by construction |
| `Mutex<T>` | kernel `sync` | yes | no |
| `Semaphore` | kernel `sync` | yes | no |
| `WaitQueue` | kernel `sync` | yes | no |
| `Condvar` | kernel `sync` | yes | no |
| `Once` / `LazyLock` | kernel `sync` | yes (while initialising) | no |

`TicketLock` is FIFO: a contender takes a ticket with `fetch_add` and spins until
the serving counter reaches it, so a CPU that has already waited cannot be
starved by later arrivals. It is a replacement for `SpinLock` where fairness
matters; both are still non-sleeping locks.

## Sleeping mutex

`MutexState` (host-tested in `centaur-lock`) owns a `locked` flag, an owner id,
and a FIFO waiter queue:

```text
lock(id):   free            -> locked, owner = id          Acquired
            owner == id     ->                             Acquired (handoff)
            otherwise       -> enqueue id                  Blocked
unlock():   waiter present  -> locked, owner = waiter      wake waiter
            no waiter       -> unlocked, owner = None
```

The kernel wrapper disables interrupts, updates the state, and then either
returns a guard or calls `block_current`. The unlock path hands the lock directly
to the oldest waiter, so the woken thread observes `owner == its id` and does not
have to race for the lock.

A `MutexGuard` is `!Send`: a thread must not migrate to another CPU while it owns
the lock.

## Semaphore

A semaphore has a permit count and a FIFO waiter queue. `signal` increments the
count and wakes the oldest waiter; the waiter re-attempts the acquisition. A
third thread may race the woken thread for the permit, in which case the waiter
simply queues again. This avoids per-thread permit ownership while keeping the
queue FIFO.

## Wait queue and condition variable

`WaitQueue` is a FIFO of thread ids. `wait` registers the current thread, sets it
`Blocked`, and schedules. `wake_one` pops one id and wakes it; `wake_all` drains
the queue. `wait_timeout` also inserts a timer-wheel entry and removes the id
from the queue if the timeout wins.

`Condvar::wait(guard)` registers the waiter **before** releasing the mutex and
does both with interrupts disabled. A notifier therefore cannot signal between
"release the mutex" and "block", which is the classic lost-wakeup race. The
kernel has one CPU, so disabling interrupts makes the pair atomic.

## Once and LazyLock

`Once` is a three-state machine: `Uninit -> Initialising -> Done`. The winner
runs the initialiser; other callers block on the once queue and are woken when
the initialiser finishes. `LazyLock<T, F>` is a `Once` plus an `Option<T>` and an
initialiser closure; `Deref` forces initialisation and returns a shared
reference. The value is immutable after initialisation.

## Global lock order

Lockdep assigns a numeric class and requires increasing order. The documented
order is:

```text
10  SCHED        run queue, per-CPU scheduling state
20  THREAD       thread lifecycle / join bookkeeping
30  TIMER        timer-wheel and sleep bookkeeping
40  MUTEX        sleeping mutex state
45  SEMAPHORE    semaphore count and wait queue
50  CONDVAR      condition-variable wait queue
55  WAITQUEUE    generic wait queue
60  ONCE         one-shot initialisation state
70  PAGING       page tables and address spaces
80  CONSOLE      console and logging
```

The exact numbers matter less than the rule: acquire lower numbers first. The
scheduler lock is the outermost scheduling lock; page-table and console locks
may be taken while sleeping primitives are not held. Never take a lower-numbered
lock while holding a higher-numbered one.

## Lockdep-lite

The `lockdep` feature compiles a small order checker (`kernel/src/lockdep.rs`).
It tracks the innermost held class and reports:

- **order inversion**: acquiring a class not greater than the held class;
- **sleeping while holding a spin lock**: `block_current`/`sleep_until` with a
  non-zero tracked depth;
- **IRQ-unsafe use**: taking a lock that is not marked IRQ-safe from interrupt
  context.

The checker is intentionally single-CPU and O(1). The `qtest-lockdep` case
deliberately acquires `SCHED`, then `MUTEX`, then a lower class and verifies that
the inversion is caught. A lockdep build is a debugging tool, not a production
configuration.

## Rules

1. Never call `block_current`, `sleep_until`, `yield_now`, or allocate while
   holding a spin lock.
2. Use `IrqSpinLock` for any state that an interrupt handler also touches.
3. Keep critical sections short; do not log or take another lock of the same
   class inside one.
4. Sleeping primitives may only be used from thread context, never from an
   interrupt handler.
5. Disable interrupts across "register waiter, then block" pairs; otherwise a
   wakeup can be lost on the same CPU.
6. Follow the global class order. If a new lock is needed, add it to the table
   and document it before using it.
