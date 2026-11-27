# ADR-0010: Scheduler policy

- Status: accepted
- Date: 2026-11-27
- Phase: 4

## Context

Phase 4 needs to run more than one kernel thread on a single CPU, preempt a
CPU-bound thread from the timer interrupt, keep latency-sensitive work ahead of
ordinary work, and avoid starving a normal thread that is ready but never
selected. The kernel also needs sleeping and wakeup operations that do not spin
and do not allocate in the scheduler's critical section.

The scheduler must be simple enough to audit, deterministic enough for the qtest
to assert on, and structured so that per-CPU state can become real SMP state
later.

## Decision

Use a **three-class preemptive round-robin scheduler** with a **four-level
hashed timer wheel**.

### Classes

- `Realtime` (0): selected before normal work. Slice 8 ticks.
- `Normal` (1): ordinary threads. Slice 4 ticks.
- `Idle` (2): one per CPU, `hlt` loop. Slice 1 tick.

Inside a class, the next thread is the first runnable candidate after the
thread that ran last. This is exact round-robin and needs no per-class queue
rotation state.

### Aging

A runnable normal thread accumulates `waited` ticks. At 100 ticks it is treated
as realtime for selection. The counter resets when the thread runs. This bounds
starvation without a full proportional-share scheduler.

### Time slices

The timer tick charges one tick to the running thread. When the slice reaches
zero, or a better-class thread is runnable, the tick requests a reschedule. A
per-CPU preemption-disable counter defers the switch; the request is re-armed
and handled on a later tick.

### Timer wheel

Sleep deadlines are absolute ticks stored in a four-level wheel (64 slots per
level, six bits per level). Level 0 covers 64 ticks, level 1 4096, level 2
262144, and level 3 everything beyond. Advancing a tick drains one level-0
bucket and cascades higher levels at their wrap boundaries. Already-due timers
go to a small pending list.

The wheel is pure logic in `centaur-sched` with unit and property tests; the
kernel only inserts thread ids and wakes them.

### No allocation under the run-queue lock

`schedule()` collects candidates into a fixed `[Candidate; 64]` array. Threads
are boxed at spawn time and never moved. Wait queues and timer-wheel buckets are
allocated when a thread/waiter is inserted, never inside `schedule`.

## Consequences

- Preemption and explicit yield use the same `switch_to`, so there is one
  register-save format and one place to audit.
- Fairness is approximate (slice-based, not virtual-runtime-based) but
  reproducible and adequate for the Phase 4 tests.
- Realtime threads can starve normal threads indefinitely; aging only protects
  normal threads from other normal threads. A future deadline scheduler should
  revisit this.
- The policy has no SMP affinity, load balancing, or cross-CPU wakeup. The
  per-CPU `PerCpu` record is the extension point.
- `sleep_ms` rounds up, so it never wakes early; the observed accuracy is within
  two timer ticks.
