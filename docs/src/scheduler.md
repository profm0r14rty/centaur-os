# Scheduler

The scheduler is a preemptive, tick-driven round-robin scheduler with three
priority classes. The pure policy lives in `centaur-sched` and is unit- and
property-tested on the host; the kernel owns thread objects and the assembly
switch.

## Classes and slices

| Class | Purpose | Slice (ticks at 1000 Hz) |
| --- | --- | --- |
| `Realtime` | latency-sensitive work | 8 |
| `Normal` | ordinary kernel threads | 4 |
| `Idle` | per-CPU `hlt` loop | 1 |

Selection always prefers a lower class number. Inside one class, the scan starts
after the thread that ran last, which rotates the class round-robin. A normal
thread that stays runnable for `AGING_TICKS` (100 ticks) without being selected
is treated as realtime for selection, bounding starvation. The promotion is
temporary: once the thread runs, its wait counter resets.

The policy function is deterministic:

```text
pick_next(candidates, last) -> Option<thread_id>
```

It has no allocation, no clock, and no side effects. The kernel passes a fixed
stack array of candidates, so `schedule()` never allocates while holding the run
queue lock.

## Tick path

The LAPIC periodic timer delivers vector `0x40`. The dispatcher:

1. increments the monotonic tick counter;
2. sends the APIC EOI (before any switch, so the next tick is not blocked);
3. calls `sched::on_tick()`.

`on_tick` advances the sleep timer wheel, wakes expired threads, charges one
tick to the running thread, ages every runnable thread, and requests a
reschedule when:

- the running thread's slice reached zero, or
- a runnable thread has a better effective class.

A reschedule request is deferred while preemption is disabled. The idle class
is always runnable, so the CPU never runs an empty queue.

## Switching

`schedule()` disables interrupts, takes the run-queue lock, selects the next
thread, updates states (`Running` -> `Runnable`, next -> `Running`), computes the
next `CR3` and `TSS.RSP0`, releases the lock, and performs `switch_to`. The
incoming thread resumes either in its trampoline (first run) or after its own
`switch_to` call.

The boot context is thread 0. It is represented by a `Thread` whose stack is the
bootstrap stack, so the first `yield` or `block` can save into it like any other
thread.

## Time slices and fairness

Four normal threads with a four-tick slice each get roughly equal CPU over a
window that is long compared with the slice. The qtest starts eight spinners,
sleeps for 150 ticks, stops them, and checks that the minimum and maximum
counts are within half the average of each other.

## Sleeping and the timer wheel

`sleep_until(deadline)` inserts `(deadline, thread_id)` into a four-level hashed
timer wheel:

- level 0: 64 ticks, one slot per tick;
- level 1: 4096 ticks;
- level 2: 262144 ticks;
- level 3: everything beyond.

Advancing one tick drains one level-0 slot and cascades higher levels at their
wrap boundaries. Timers that are already due at insertion go into a small
pending list and fire on the next advance. Expired threads become `Runnable` and
the normal preemption check picks them up.

`sleep_ms(ms)` converts milliseconds to ticks with `div_ceil`, so it never
sleeps for less than the requested duration. The qtest sleeps for 20 ticks and
requires an observed delta of 20 to 22 ticks.

The wheel is pure logic in `centaur-sched`; property tests insert random
deadlines and verify that every timer fires exactly once, in deadline order.

## Block, wake, and exit

- `block_current()` marks the running thread `Blocked` and schedules.
- `wake(id)` marks a blocked thread `Runnable` and requests a reschedule.
- `exit_current()` marks the thread `Dead` and schedules permanently.

Wait queues, mutexes, semaphores, and condition variables build on these three
operations. All of them queue the thread and change its state with interrupts
disabled, so a wakeup cannot be lost between registration and the switch.

## Idle behaviour

When every other thread is blocked, the scheduler selects the idle thread. It
executes `hlt` until the next interrupt; the timer tick then re-evaluates the
run queue. A woken realtime or normal thread is selected at that tick because
its class beats `Idle`.

## Limitations

- Priority is fixed at spawn time; there is no nice/renice interface.
- Slices are in timer ticks, not virtual runtime, so fairness is approximate
  rather than proportional.
- User threads are pinned to one CPU until address-space activation is
  per-CPU; only kernel threads migrate through work stealing.
- The BSP advances the global timer wheel; AP ticks charge the current slice
  but do not advance sleeping timers independently.

## SMP scheduling

Every CPU owns a fixed-capacity FIFO run queue behind its own `IrqSpinLock`.
Selection still applies the class/aging policy to that queue only, so a CPU
never scans another CPU's runnable set.

* **Affinity.** `Thread::affinity` is a CPU bit mask. `spawn` pins kernel
  threads to the spawning CPU (deterministic self-tests); `spawn_on` pins to an
  explicit CPU; `spawn_unbound` allows migration. User threads are pinned to
  one CPU until address-space activation is per-CPU.
* **Work stealing.** An idle CPU reads the per-CPU load counters and
  `try_lock`s exactly one victim queue (pull-only). It moves up to half of that
  queue, filtering by each thread's affinity. Two run-queue locks are never
  held at once.
* **Periodic balancing.** Every 16 ticks the BSP compares loads and sends a
  reschedule IPI to idle CPUs when another CPU is overloaded; those CPUs then
  steal. The balancer never moves a thread itself, which avoids a window where
  a thread is in neither a queue nor running.
* **Wakeups.** `Thread::state` is atomic. A waker either changes `Blocked` to
  `Runnable` and queues the thread, or records `wake_pending` when the blocker
  is still running. A scheduler pass only re-queues the outgoing thread when it
  is still runnable, and `on_queue` prevents a second link.
* **Timer.** Each CPU runs a periodic LAPIC timer, but only the BSP advances
  the global tick counter and the timer wheel. AP ticks charge the running
  thread's slice.
* **Idle.** `sti; hlt` (or `monitor`/`mwait` when CPUID and
  `IA32_MISC_ENABLE` allow it) until the queue or `need_resched` is non-empty.

### IPIs

| Vector | Purpose |
| ---: | --- |
| `0xF0` | reschedule the target |
| NMI | TLB shootdown epoch (works with IF=0) |
| `0xF2` | run a function on the target (test/diagnostic only) |
| NMI | panic-stop-all (same vector; panic flag wins first) |

The TLB protocol is documented in `locking.md`: the initiator updates the PTE,
releases the page-table lock, bumps the epoch, flushes locally, IPIs every other
online CPU, and waits for their acknowledgements before freeing the frame.
