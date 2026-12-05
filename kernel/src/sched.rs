//! Per-CPU scheduler, work stealing, and sleep management.
//!
//! # Policy
//!
//! Every CPU owns a fixed-capacity FIFO run queue. Selection still uses
//! [`centaur_sched::pick_next`] over that CPU's queue: realtime beats normal,
//! normal beats idle, and normal threads age into the realtime class after
//! [`centaur_sched::AGING_TICKS`] ticks to bound starvation. A run queue and
//! its load counter are the only shared state on the hot path.
//!
//! # Placement and migration
//!
//! A new thread starts on the CPU that spawned it if its affinity allows it;
//! `spawn_on` pins it explicitly. Woken threads prefer their `last_cpu`.
//! Idle CPUs steal half of the busiest neighbour's queue (pull-only), and the
//! BSP periodically nudges idle CPUs with a reschedule IPI when another CPU is
//! overloaded. Two run-queue locks are never held at once.
//!
//! # Blocking and wakeups
//!
//! `Thread::state` is atomic and every blocking transition follows the same
//! handshake:
//!
//! 1. the blocker stores `Blocked` (Release);
//! 2. a waker does `compare_exchange(Blocked, Runnable, AcqRel)`;
//! 3. if that fails because the blocker is still running, the waker sets
//!    `wake_pending` (Release) and the blocker cancels the sleep after
//!    observing it (Acquire).
//!
//! `on_queue` guarantees a thread is linked at most once. A thread that set
//! `Blocked` or `Dead` before calling [`schedule`] is never re-enqueued.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_sched::{
    choose_cpu, pick_next, pick_victim, should_nudge, slice_for, Candidate, Class, CpuSet,
    RunQueue, TimerWheel,
};
use centaur_trace::events;

use crate::hoofprint::trace;
use crate::mm::stack::{self, Stack};
use crate::sync::SyncUnsafeCell;
use crate::thread::{self, Thread, ThreadState, WakeResult};
use crate::{cpu, gdt, percpu, smp, timer};

/// Maximum number of kernel threads (including idle and the boot thread).
pub const MAX_THREADS: usize = 64;
/// Number of slots in the id-to-pointer table.
///
/// Thread ids are monotonic and are never reused, because a process may still
/// hold an old id in its thread list. The table is a small open set: a lookup
/// scans it and compares the thread's own id, so an old id can never resolve to
/// a new thread even after wraparound.
pub const MAX_TIDS: usize = 128;
/// Kernel stack size for a spawned thread.
pub const THREAD_STACK_SIZE: u64 = 32 * 1024;

/// Per-CPU run queue capacity. It equals [`MAX_THREADS`], so a push cannot
/// fail while the global thread bound holds.
const RUN_QUEUE_CAPACITY: usize = MAX_THREADS;

/// Scheduler registry: owns every `Arc<Thread>` and the timer wheel.
struct Scheduler {
    threads: Vec<Arc<Thread>>,
    wheel: TimerWheel,
    now: u64,
    next_id: u64,
}

// SAFETY: `Scheduler` is only accessed through `SCHED`'s interrupt-safe lock.
// The raw thread pointers refer to boxes that are never freed in 10.2.
unsafe impl Send for Scheduler {}

static SCHED: IrqSpinLock<Option<Scheduler>> = IrqSpinLock::new(None);
/// Global id-to-pointer table used by the hot path and by foreign wakeups.
static THREAD_TABLE: [AtomicPtr<Thread>; MAX_TIDS] =
    [const { AtomicPtr::new(ptr::null_mut()) }; MAX_TIDS];
/// One run queue per CPU. Lock order: only one queue is ever held.
static QUEUES: [IrqSpinLock<RunQueue<RUN_QUEUE_CAPACITY>>; percpu::MAX_CPUS] =
    [const { IrqSpinLock::new(RunQueue::new()) }; percpu::MAX_CPUS];
/// Runnable count plus running thread, per CPU. A stale read only delays a
/// steal or a balancing nudge, so `Relaxed` is sufficient.
static LOAD: [AtomicU64; percpu::MAX_CPUS] = [const { AtomicU64::new(0) }; percpu::MAX_CPUS];
/// Last selected id, per CPU, for round-robin selection.
static LAST_ID: [AtomicU64; percpu::MAX_CPUS] = [const { AtomicU64::new(0) }; percpu::MAX_CPUS];
/// Last tick at which the BSP nudged idle CPUs.
static LAST_BALANCE: AtomicU64 = AtomicU64::new(0);
/// Number of completed context switches, for diagnostics and tests.
static SWITCHES: AtomicU64 = AtomicU64::new(0);
/// Set once [`init`] succeeded.
static READY: AtomicU64 = AtomicU64::new(0);
/// Whether the idle loop may use `monitor`/`mwait`.
static MWAIT: AtomicBool = AtomicBool::new(false);

/// Idle threads owned by application processors. Deliberately kept out of the
/// BSP registry and out of every run queue.
static AP_IDLE: [SyncUnsafeCell<Option<Arc<Thread>>>; percpu::MAX_CPUS] =
    [const { SyncUnsafeCell::new(None) }; percpu::MAX_CPUS];

/// Initialise the run queues, the boot thread, and this CPU's idle thread.
pub fn init() -> bool {
    if READY.load(Ordering::Acquire) != 0 {
        return true;
    }
    let cpu_id = percpu::init();
    if !percpu::is_initialised() || percpu::cpu_id() != cpu_id {
        warn!(target: "sched", "per-CPU GS base did not install");
        return false;
    }
    let boot_top = stack::boot_top();
    if boot_top == 0 {
        warn!(target: "sched", "no bootstrap stack; scheduler not started");
        return false;
    }

    let Some(idle_stack) = stack::alloc(THREAD_STACK_SIZE) else {
        warn!(target: "sched", "cannot allocate the idle stack");
        return false;
    };
    let idle = Arc::new(Thread::new(
        1,
        String::from("idle"),
        idle_stack,
        idle_entry,
        Class::Idle,
    ));
    idle.set_affinity(CpuSet::one(cpu_id));
    let idle_pointer = Arc::as_ptr(&idle).cast_mut();

    let boot = Thread::bootstrap(0, String::from("boot"), boot_top, Class::Normal);
    boot.set_state(ThreadState::Running);
    boot.set_affinity(CpuSet::one(cpu_id));
    let boot = Arc::new(boot);
    let boot_pointer = Arc::as_ptr(&boot).cast_mut();

    publish(boot_pointer);
    publish(idle_pointer);
    let mut threads = Vec::with_capacity(MAX_THREADS);
    threads.push(boot);
    threads.push(idle);

    let scheduler = Scheduler {
        threads,
        wheel: TimerWheel::new(timer::ticks()),
        now: timer::ticks(),
        // Ids 0..MAX_CPUS are reserved for the boot thread and the per-CPU
        // idle threads (1 + index).
        next_id: percpu::MAX_CPUS as u64 + 1,
    };
    // SAFETY: boot-time initialisation is single-threaded and interrupts are
    // disabled on this CPU until the timer self-test enables them.
    unsafe {
        percpu::set_current(boot_pointer);
        percpu::set_idle(idle_pointer);
    }
    gdt::set_rsp0(boot_top);
    // SAFETY: the boot thread runs on the bootstrap stack, whose top is valid.
    unsafe { percpu::set_kernel_stack(boot_top) };
    *SCHED.lock() = Some(scheduler);
    READY.store(1, Ordering::Release);
    MWAIT.store(crate::features::monitor_mwait(), Ordering::Release);
    // SAFETY: the idle pointer was installed from a live boxed thread above.
    let idle_id = unsafe { (*percpu::idle()).id };
    info!(
        target: "sched",
        "scheduler ready on cpu {}: {} threads max, tick {} Hz, idle thread {}, per-CPU run queues",
        cpu_id,
        MAX_THREADS,
        timer::tick_hz(),
        idle_id,
    );
    true
}

/// Whether the scheduler has been initialised.
pub fn is_ready() -> bool {
    READY.load(Ordering::Acquire) != 0
}

/// Publish a thread in the id table. Called once, before the id is queued.
fn publish(thread: *mut Thread) {
    // The registry lock serialises publishers, so finding a free slot and
    // filling it cannot race with another publish.
    for slot in THREAD_TABLE.iter() {
        if slot.load(Ordering::Acquire).is_null() {
            slot.store(thread, Ordering::Release);
            return;
        }
    }
}

/// Look up a thread by id.
pub fn lookup(id: u64) -> Option<*mut Thread> {
    for slot in THREAD_TABLE.iter() {
        let pointer = slot.load(Ordering::Acquire);
        if pointer.is_null() {
            continue;
        }
        // SAFETY: published pointers name live threads (they are cleared before
        // the owning `Arc` is dropped).
        if unsafe { (*pointer).id } == id {
            return Some(pointer);
        }
    }
    None
}

/// Spawn a kernel thread in the normal class.
pub fn spawn_kernel(name: &str, entry: extern "C" fn() -> !) -> Option<u64> {
    spawn(name, entry, Class::Normal)
}

/// Spawn a kernel thread in an explicit class.
pub fn spawn(name: &str, entry: extern "C" fn() -> !, class: Class) -> Option<u64> {
    let stack = stack::alloc(THREAD_STACK_SIZE)?;
    let boxed = Arc::new(Thread::new(0, String::from(name), stack, entry, class));
    insert_thread(boxed)
}

/// Spawn a kernel thread pinned to `cpu`.
#[cfg_attr(not(feature = "qtest-smp-sched"), allow(dead_code))] // Used by the SMP self-test and 10.3.
pub fn spawn_on(name: &str, entry: extern "C" fn() -> !, class: Class, cpu: u32) -> Option<u64> {
    let stack = stack::alloc(THREAD_STACK_SIZE)?;
    let boxed = Arc::new(Thread::new(0, String::from(name), stack, entry, class));
    boxed.set_affinity(CpuSet::one(cpu));
    insert_thread(boxed)
}

/// Spawn a kernel thread that may migrate anywhere (work stealing / balancing).
///
/// Ordinary `spawn` threads are pinned to the spawning CPU so deterministic
/// self-tests keep their ordering; unbound threads are what the SMP scheduler
/// tests use to exercise stealing.
#[cfg_attr(not(feature = "qtest-smp-sched"), allow(dead_code))] // Used by 10.3.
pub fn spawn_unbound(name: &str, entry: extern "C" fn() -> !, class: Class) -> Option<u64> {
    let stack = stack::alloc(THREAD_STACK_SIZE)?;
    let boxed = Arc::new(Thread::new(0, String::from(name), stack, entry, class));
    boxed.set_affinity(online_set());
    insert_thread(boxed)
}

/// Insert an already-constructed thread into the run queues and assign its id.
///
/// The thread must not yet have an id (`0`). Returns the assigned id, or `None`
/// when the registry or the id table is full.
pub fn insert_thread(boxed: Arc<Thread>) -> Option<u64> {
    let pointer = Arc::as_ptr(&boxed).cast_mut();
    let class = boxed.class;
    let (id, stored_name) = {
        let mut guard = SCHED.lock();
        let scheduler = guard.as_mut()?;
        if scheduler.threads.len() >= MAX_THREADS {
            return None;
        }
        let id = scheduler.next_id;
        scheduler.next_id = scheduler.next_id.wrapping_add(1);
        // SAFETY: `pointer` refers to the `Arc` we are about to move into the
        // vector. Moving an `Arc` does not move its heap allocation, so the
        // pointer remains valid.
        let stored_name = unsafe {
            (*pointer).id = id;
            (*pointer).name.clone()
        };
        publish(pointer);
        scheduler.threads.push(boxed);
        (id, stored_name)
    };

    // Kernel threads default to the spawning CPU so deterministic self-tests
    // keep their ordering. User threads default to the online set: their
    // address space is activated per CPU, so there is no reason to pin them.
    // `spawn_unbound` and `thread_create` can still choose an explicit mask.
    // SAFETY: the thread is not published yet, so this CPU has exclusive
    // access to its affinity field.
    let mut affinity = unsafe { (*pointer).affinity() };
    if affinity.mask() == u64::MAX {
        // SAFETY: the thread is not published yet.
        // The initial thread of a spawned process stays on the spawning CPU;
        // `thread_create` can place additional threads on any online CPU.
        affinity = CpuSet::one(percpu::cpu_id());
        // SAFETY: the thread is not published yet.
        unsafe { (*pointer).set_affinity(affinity) };
    }
    let online = online_set();
    let target = choose_cpu(affinity, online, percpu::cpu_id()).unwrap_or(percpu::BOOT_CPU);
    if !enqueue(pointer, target) {
        return None;
    }
    if target != percpu::cpu_id() {
        smp::resched_cpu(target);
    }
    centaur_log::debug!(
        target: "sched",
        "spawned thread {} '{}' ({:?}) on cpu {}",
        id,
        stored_name,
        class,
        target,
    );
    Some(id)
}

/// The set of online CPUs.
fn online_set() -> CpuSet {
    let mask = smp::online_mask();
    if mask == 0 {
        CpuSet::one(percpu::BOOT_CPU)
    } else {
        CpuSet::from_mask(mask)
    }
}

/// Link a thread into `cpu`'s queue.
fn enqueue(thread: *mut Thread, cpu: u32) -> bool {
    let index = cpu as usize;
    if index >= percpu::MAX_CPUS {
        return false;
    }
    // SAFETY: the thread comes from the registry's `Arc` and is live.
    let id = unsafe { (*thread).id };
    let mut queue = QUEUES[index].lock();
    if queue.push(id).is_err() {
        return false;
    }
    LOAD[index].fetch_add(1, Ordering::Relaxed);
    true
}

/// Yield the CPU to the next runnable thread.
pub fn yield_now() {
    if !is_ready() {
        return;
    }
    if percpu::preempt_disabled() {
        percpu::request_resched();
        return;
    }
    let current = percpu::current();
    if !current.is_null() {
        // SAFETY: the per-CPU current pointer is a live thread.
        unsafe { (*current).set_state(ThreadState::Runnable) };
    }
    schedule();
}

/// Block the current thread until [`wake`] is called for it.
pub fn block_current() {
    if !is_ready() {
        return;
    }
    let current = percpu::current();
    if current.is_null() {
        return;
    }
    // SAFETY: the per-CPU current pointer is a live thread.
    if !unsafe { (*current).try_block() } {
        // A wake arrived before the block: cancel it instead of sleeping.
        return;
    }
    schedule();
}

/// Mark a thread runnable and place it on a CPU inside its affinity mask.
pub fn wake(id: u64) {
    let Some(thread) = lookup(id) else {
        return;
    };
    // SAFETY: the table only publishes live threads.
    match unsafe { (*thread).wake_request() } {
        WakeResult::Enqueued => {
            // SAFETY: as above; affinity and last_cpu are atomic fields of a
            // live thread.
            let (affinity, hint) = unsafe {
                (
                    (*thread).affinity(),
                    (*thread).last_cpu.load(Ordering::Relaxed),
                )
            };
            let target = choose_cpu(affinity, online_set(), hint).unwrap_or(percpu::cpu_id());
            if enqueue(thread, target) && target != percpu::cpu_id() {
                smp::resched_cpu(target);
            }
        }
        // The thread has not blocked yet: the pending bit is already published.
        WakeResult::Pending | WakeResult::Dead => {}
    }
}

/// Force a Runnable thread that is not linked into a run queue back onto one.
///
/// Used by process teardown after a kill: a thread can be left Runnable but
/// unqueued if a timer and a wake raced. Unlike a normal wake this also clears
/// the pending bit, because the kill is the reason the thread must run.
pub fn force_wake(id: u64) {
    let Some(thread) = lookup(id) else {
        return;
    };
    // SAFETY: the table publishes live threads.
    let (state, on_queue, affinity, hint) = unsafe {
        (
            (*thread).state(),
            (*thread).on_queue.load(Ordering::Acquire),
            (*thread).affinity(),
            (*thread).last_cpu.load(Ordering::Relaxed),
        )
    };
    // SAFETY: the table publishes live threads.
    if state != ThreadState::Runnable || unsafe { (*thread).on_cpu.load(Ordering::Acquire) } {
        return;
    }
    // Kill is terminal: forget a stale queue flag and link the thread exactly
    // once. A thread that is actually Running has state Running, not Runnable.
    let _ = on_queue;
    // SAFETY: as above.
    unsafe {
        (*thread)
            .state
            .fetch_and(!thread::WAKE_BIT, Ordering::AcqRel);
        (*thread).on_queue.store(false, Ordering::Release);
    }
    let target = choose_cpu(affinity, online_set(), hint).unwrap_or(percpu::cpu_id());
    if enqueue(thread, target) && target != percpu::cpu_id() {
        smp::resched_cpu(target);
    }
}

/// Retire a killed thread that is not currently executing on any CPU.
///
/// A blocked or queued thread cannot run the return-to-user kill check, so kill
/// removes it from every run queue, marks it dead, and performs the normal
/// retirement accounting. A thread with `on_cpu` set is still executing (or
/// between selection and switch) and must be left to the IPI/return path.
pub fn retire_off_cpu(id: u64) -> bool {
    let Some(thread) = lookup(id) else {
        return false;
    };
    // SAFETY: the table publishes live threads.
    let (state, on_cpu) = unsafe { ((*thread).state(), (*thread).on_cpu.load(Ordering::Acquire)) };
    if state == ThreadState::Running || on_cpu {
        return false;
    }
    for (index, queue) in QUEUES.iter().enumerate() {
        let mut queue = queue.lock();
        if queue.remove(id) {
            LOAD[index].fetch_sub(1, Ordering::Relaxed);
        }
    }
    // SAFETY: the thread is published and was removed from every queue.
    unsafe {
        (*thread).on_queue.store(false, Ordering::Release);
        (*thread).set_state(ThreadState::Dead);
        (*thread).switched_out.store(true, Ordering::Release);
    }
    crate::process::on_thread_retired(thread);
    true
}

/// Sleep until the absolute tick `deadline`.
pub fn sleep_until(deadline: u64) {
    if !is_ready() {
        return;
    }
    let current = percpu::current();
    if current.is_null() {
        return;
    }
    let now = timer::ticks();
    if deadline <= now {
        return;
    }
    // SAFETY: the per-CPU current pointer names a live thread.
    let id = unsafe { (*current).id };
    {
        let mut guard = SCHED.lock();
        let Some(scheduler) = guard.as_mut() else {
            return;
        };
        scheduler.wheel.insert(deadline, id);
        scheduler.now = scheduler.now.max(now);
    }
    // SAFETY: the per-CPU current pointer is a live thread.
    if !unsafe { (*current).try_block() } {
        if let Some(scheduler) = SCHED.lock().as_mut() {
            scheduler.wheel.remove(id);
        }
        return;
    }
    schedule();
}

/// Sleep for at least `milliseconds`.
#[cfg(feature = "selftest")]
pub fn sleep_ms(milliseconds: u64) {
    sleep_ns(milliseconds.saturating_mul(1_000_000));
}

/// Sleep for at least `nanoseconds`.
pub fn sleep_ns(nanoseconds: u64) {
    let hz = u64::from(timer::tick_hz().max(1));
    let ticks = nanoseconds
        .saturating_mul(hz)
        .div_ceil(1_000_000_000)
        .max(1);
    sleep_until(timer::ticks().saturating_add(ticks));
}

/// Current scheduler tick (the timer tick counter).
pub fn now_ticks() -> u64 {
    timer::ticks()
}

/// Exit the current thread and never return to it.
pub fn exit_current() -> ! {
    if is_ready() {
        let current = percpu::current();
        if !current.is_null() {
            // SAFETY: the per-CPU current pointer is a live thread. The stack
            // is abandoned, not freed, because the switch still runs on it.
            unsafe { (*current).set_state(ThreadState::Dead) };
        }
        schedule();
    }
    cpu::halt_loop()
}

/// Return the state of a thread, for tests and diagnostics.
#[cfg(feature = "selftest")]
pub fn state_of(id: u64) -> Option<ThreadState> {
    // SAFETY: the table publishes live threads only.
    lookup(id).map(|thread| unsafe { (*thread).state() })
}

/// Number of live thread objects in the registry.
#[cfg(feature = "selftest")]
pub fn thread_count() -> usize {
    SCHED
        .lock()
        .as_ref()
        .map_or(0, |scheduler| scheduler.threads.len())
}

/// Number of completed context switches.
#[cfg(feature = "selftest")]
pub fn switches() -> u64 {
    SWITCHES.load(Ordering::Acquire)
}

/// Number of runnable threads on `cpu`.
pub fn queue_len(cpu: u32) -> usize {
    QUEUES
        .get(cpu as usize)
        .map_or(0, |queue| queue.lock().len())
}

/// Mark the thread that just switched into this CPU as safe to reap.
fn note_previous() {
    let previous = percpu::take_previous();
    if previous.is_null() {
        return;
    }
    // SAFETY: the previous pointer was installed by the scheduler on this CPU
    // and refers to a live (possibly dead) thread.
    unsafe {
        (*previous).on_cpu.store(false, Ordering::Release);
        if (*previous).state() == ThreadState::Dead {
            (*previous).switched_out.store(true, Ordering::Release);
            // The process's live-thread count drops only after the final
            // switch, so `wait` can never reap an address space that is still
            // loaded on this CPU.
            crate::process::on_thread_retired(previous);
        }
    }
}

/// Reap exited threads whose final switch has completed.
///
/// `current` must be the calling thread: it can never be reaped, even if a bug
/// left it marked dead.
pub fn reap(current: *mut Thread) {
    // Only the BSP reaps. Application processors must stay free to answer a
    // TLB IPI; reaping can free heap objects and unmap pages, and doing that on
    // several CPUs at once turns allocator lock contention into shootdown
    // timeouts.
    if percpu::cpu_index() != percpu::BOOT_CPU {
        return;
    }
    let mut stacks = [Stack {
        base: 0,
        top: 0,
        guard: 0,
    }; 16];
    let mut count = 0;
    {
        // Never block here: a CPU waiting on the registry with interrupts
        // disabled cannot answer a TLB IPI, and the registry holder may itself
        // be waiting for that acknowledgement inside the allocator. A skipped
        // reap is retried on the next idle pass.
        let Some(mut guard) = SCHED.try_lock() else {
            return;
        };
        let Some(scheduler) = guard.as_mut() else {
            return;
        };
        let mut index = 0;
        while index < scheduler.threads.len() && count < stacks.len() {
            let thread = Arc::as_ptr(&scheduler.threads[index]).cast_mut();
            // SAFETY: the registry owns the thread, so the pointer is live; the
            // state and switched_out fields are atomic.
            let reapable = thread != current
                && unsafe {
                    (*thread).state() == ThreadState::Dead
                        && (*thread).switched_out.load(Ordering::Acquire)
                };
            if !reapable {
                index += 1;
                continue;
            }
            let removed = scheduler.threads.swap_remove(index);
            let pointer = Arc::as_ptr(&removed).cast_mut();
            // SAFETY: the registry entry is still alive until `removed` drops
            // at the end of this scope; read its immutable stack copy and id.
            let stack = unsafe { (*pointer).stack };
            stacks[count] = stack;
            count += 1;
            for slot in THREAD_TABLE.iter() {
                if slot.load(Ordering::Acquire) == pointer {
                    slot.store(ptr::null_mut(), Ordering::Release);
                    break;
                }
            }
            // Do not free the Thread object yet: another CPU may have loaded
            // this pointer from THREAD_TABLE before the slot was cleared.
            // SAFETY: `pointer` is still owned by `removed`; a dead thread is
            // never selected, so its stack/FPU area is unreachable.
            unsafe { (*pointer).fpu.free() };
            core::mem::forget(removed);
        }
    }
    // Kernel stacks are retained: a racing lookup can still hold a dead
    // thread pointer. R4.2 keeps the thread object alive for the same reason.
    let _ = &stacks[..count];
}

/// Called by the new-thread trampoline before the entry function.
#[no_mangle]
pub extern "C" fn centaur_thread_start() {
    note_previous();
    reap(percpu::current());
}

/// Consume the outgoing thread record on the first kernel entry of a new user
/// thread.
///
/// A brand-new user thread reaches ring 3 without passing through
/// `centaur_thread_start`; the first system call or interrupt performs the same
/// bookkeeping without touching the initial `iretq` frame.
pub fn consume_previous() {
    if !is_ready() || !percpu::is_initialised() {
        return;
    }
    note_previous();
}

/// Called from the timer interrupt after the APIC EOI.
///
/// Every CPU charges its running thread. Only the BSP advances the global
/// clock, the timer wheel, and the periodic balancer.
pub fn on_tick() {
    if !is_ready() {
        return;
    }
    let cpu = percpu::cpu_id();
    if cpu == percpu::BOOT_CPU {
        advance_clock();
        balance_tick();
    }
    let mut resched = false;
    let current = percpu::current();
    if !current.is_null() && current != percpu::idle() {
        // SAFETY: the per-CPU current pointer is a live thread and this CPU is
        // the only one that mutates its scheduling fields.
        unsafe {
            let thread = &mut *current;
            thread.run_ticks = thread.run_ticks.saturating_add(1);
            if thread.slice > 0 {
                thread.slice -= 1;
            }
            if thread.slice == 0 {
                resched = true;
            }
        }
    }

    {
        let queue = QUEUES[cpu as usize].lock();
        let mut ids = [0u64; RUN_QUEUE_CAPACITY];
        let count = queue.snapshot(&mut ids);
        for &id in ids.iter().take(count) {
            let Some(thread) = lookup(id) else {
                continue;
            };
            // SAFETY: this CPU owns the queue, so no other CPU writes these
            // scheduling fields for a queued thread.
            unsafe {
                (*thread).waited = (*thread).waited.saturating_add(1);
                if (!current.is_null())
                    && (*thread).effective_class() < (*current).effective_class()
                {
                    resched = true;
                }
            }
        }
    }

    let requested = percpu::take_resched();
    if resched || requested {
        if percpu::preempt_disabled() {
            percpu::request_resched();
        } else {
            schedule();
        }
    }
}

/// Enter the scheduler after a reschedule IPI.
pub fn preempt_now() {
    if is_ready() && !percpu::preempt_disabled() {
        schedule();
    }
}

/// Advance the global tick, expire sleepers, and wake them.
fn advance_clock() {
    let now = timer::ticks();
    let mut expired = Vec::new();
    {
        let mut guard = SCHED.lock();
        let Some(scheduler) = guard.as_mut() else {
            return;
        };
        if now > scheduler.now {
            expired = scheduler.wheel.advance(now);
            scheduler.now = now;
        }
    }
    for timer in expired {
        wake(timer.id);
    }
}

/// Periodic balancing: nudge idle CPUs so they retry stealing.
fn balance_tick() {
    let now = timer::ticks();
    let last = LAST_BALANCE.load(Ordering::Relaxed);
    let online = online_set();
    let mut idle = CpuSet::EMPTY;
    let mut overloaded = CpuSet::EMPTY;
    for cpu in 0..percpu::MAX_CPUS as u32 {
        if !online.contains(cpu) {
            continue;
        }
        let load = LOAD[cpu as usize].load(Ordering::Relaxed);
        if load == 0 {
            idle.insert(cpu);
        } else if load >= 2 {
            overloaded.insert(cpu);
        }
    }
    if !should_nudge(now, last, online, idle, overloaded) {
        return;
    }
    LAST_BALANCE.store(now, Ordering::Relaxed);
    for cpu in 0..percpu::MAX_CPUS as u32 {
        if idle.contains(cpu) && cpu != percpu::cpu_id() {
            smp::resched_cpu(cpu);
        }
    }
}

/// Select and perform a context switch on this CPU.
fn schedule() {
    let flags = cpu::read_flags();
    cpu::disable_interrupts();

    let current = percpu::current();
    let cpu = percpu::cpu_id();
    if !is_ready() || current.is_null() {
        crate::kqtest!(
            "QTEST: schedule early ready={} current={:#x}",
            is_ready(),
            current as usize
        );
        cpu::write_flags(flags);
        return;
    }

    // Put the outgoing thread back unless it deliberately left the runnable
    // set or was already re-queued by a waker.
    if current != percpu::idle() {
        // SAFETY: the per-CPU current pointer is a live thread.
        let state = unsafe { (*current).state() };
        if state == ThreadState::Running || state == ThreadState::Runnable {
            // SAFETY: as above.
            unsafe {
                (*current).set_state(ThreadState::Runnable);
                if !(*current).on_queue.load(Ordering::Acquire) && !enqueue(current, cpu) {
                    // A full queue cannot happen under the global thread bound;
                    // keep running rather than losing the thread.
                    (*current).set_state(ThreadState::Running);
                    cpu::write_flags(flags);
                    return;
                }
            }
        }
    }

    let mut next: *mut Thread = pop_next(cpu, current);
    if next.is_null() {
        next = steal_one(cpu);
    }
    if next.is_null() {
        next = percpu::idle();
    }
    if !next.is_null() && next != current {
        // SAFETY: `next` came from the published table or the per-CPU idle slot.
        if unsafe {
            (*next).on_cpu.load(Ordering::Acquire) || (*next).state() != ThreadState::Runnable
        } {
            next = percpu::idle();
        }
    }
    if next.is_null() || next == current {
        // SAFETY: `next` is the current thread (or the idle fallback).
        if next == current && current != percpu::idle() {
            // SAFETY: `current` is the live running thread of this CPU.
            unsafe { (*current).begin_run() };
        }
        cpu::write_flags(flags);
        return;
    }

    let (next_cr3, next_top) = {
        // SAFETY: `next` came from the published table or the per-CPU idle
        // pointer, both of which name live threads.
        let thread = unsafe { &mut *next };
        thread.begin_run();
        thread.on_queue.store(false, Ordering::Release);
        thread.waited = 0;
        thread.slice = slice_for(thread.class);
        thread.last_cpu.store(cpu, Ordering::Relaxed);
        (thread.cr3(), thread.stack_top())
    };
    // SAFETY: `next` is a live thread selected from the queue or the idle slot.
    let next_id = unsafe { (*next).id };
    // A saved stack pointer outside the incoming thread's own stack means the
    // thread was freed or its stack was reused. Fail loudly instead of
    // returning into whatever the stale memory contains.
    // SAFETY: `next` is a live thread.
    unsafe {
        let stack = (*next).stack;
        let rsp = (*next).saved_rsp;
        if stack.top != 0 && !(rsp > stack.base && rsp <= stack.top) {
            panic!(
                "thread {} saved rsp {:#x} outside stack {:#x}..{:#x}",
                next_id, rsp, stack.base, stack.top
            );
        }
    }
    LAST_ID[cpu as usize].store(next_id, Ordering::Relaxed);
    // SAFETY: `current` and `next` are live threads; their ids and classes are
    // stable while the scheduler holds this CPU with interrupts disabled.
    let (current_id, class) = unsafe { ((*current).id, (*next).class as u32) };
    trace!(events::CONTEXT_SWITCH, current_id, next_id, class);

    let current_cr3 = cpu::read_cr3() & !0xFFF;
    if current_cr3 != next_cr3 {
        // SAFETY: `current` and `next` are live threads. Attach before the CR3
        // write so a concurrent shootdown either sees this CPU or this CPU
        // loads the root after the shooter's PTE update. Detach only after the
        // switch away, when the old non-global translations are gone.
        unsafe {
            (*next).attach_space(cpu);
            cpu::write_cr3(next_cr3);
            (*current).detach_space(cpu);
        }
    }
    // SAFETY: `next` is a live thread.
    if unsafe { !(*next).process.is_null() } {
        crate::syscall::ensure_msrs();
    }
    gdt::set_rsp0(next_top);
    // SAFETY: `next_top` is the incoming thread's kernel stack top, kept in
    // lockstep with `TSS.RSP0` so the syscall entry switches correctly.
    unsafe { percpu::set_kernel_stack(next_top) };
    // Save the outgoing FPU state and restore the incoming state eagerly. This
    // runs with interrupts disabled and before the stack switch, so no other
    // thread can observe the live register file in between.
    // SAFETY: both pointers name live threads selected under the scheduler's
    // per-CPU ownership; the outgoing save happens before the switch.
    unsafe {
        crate::fpu::save(&*current);
        crate::fpu::switch_to(&*next);
    }
    // SAFETY: the outgoing field belongs to the live current thread, `next`
    // was prepared by `Thread::new` or saved by a previous switch, and
    // interrupts are disabled.
    unsafe {
        percpu::set_previous(current);
        percpu::set_current(next);
        SWITCHES.fetch_add(1, Ordering::Relaxed);
        thread::switch(&mut (*current).saved_rsp, (*next).saved_rsp);
    }
    // Execution resumes here when this thread is selected again: we are the
    // incoming thread from the perspective of our own previous switch.
    // SAFETY: `current` is the thread that has just been resumed and owns the
    // running stack.
    unsafe { percpu::set_current(current) };
    note_previous();
    reap(current);
    cpu::write_flags(flags);
}

/// Pop the next thread from `cpu`'s queue using the class/aging policy.
fn pop_next(cpu: u32, current: *mut Thread) -> *mut Thread {
    let mut queue = QUEUES[cpu as usize].lock();
    let mut ids = [0u64; RUN_QUEUE_CAPACITY];
    let count = queue.snapshot(&mut ids);
    if count == 0 {
        return ptr::null_mut();
    }
    let mut candidates = [Candidate::new(0, Class::Idle, 0); RUN_QUEUE_CAPACITY];
    let mut pointers = [ptr::null_mut(); RUN_QUEUE_CAPACITY];
    let mut used = 0;
    for &id in ids.iter().take(count) {
        let Some(thread) = lookup(id) else {
            continue;
        };
        // SAFETY: the table publishes live threads; this CPU owns the queue.
        let thread_ref = unsafe { &*thread };
        if thread != current
            && (thread_ref.on_cpu.load(Ordering::Acquire)
                || thread_ref.state() != ThreadState::Runnable)
        {
            continue;
        }
        candidates[used] = Candidate::new(id, thread_ref.class, thread_ref.waited);
        pointers[used] = thread;
        used += 1;
    }
    if used == 0 {
        return ptr::null_mut();
    }
    let last = LAST_ID[cpu as usize].load(Ordering::Relaxed);
    let Some(chosen) = pick_next(&candidates[..used], last) else {
        return ptr::null_mut();
    };
    let Some(position) = candidates[..used].iter().position(|c| c.id == chosen) else {
        return ptr::null_mut();
    };
    if !queue.remove(chosen) {
        return ptr::null_mut();
    }
    // SAFETY: the queue lock serialises the flag with `enqueue`.
    unsafe {
        (*pointers[position])
            .on_queue
            .store(false, Ordering::Release)
    };
    LOAD[cpu as usize].fetch_sub(1, Ordering::Relaxed);
    pointers[position]
}

/// Try to steal work from the busiest neighbour.
///
/// Only one victim queue lock is taken at a time, and only via `try_lock`, so
/// an idle CPU never spins behind a busy CPU.
fn steal_one(cpu: u32) -> *mut Thread {
    let online = online_set();
    let mut loads = [0u32; percpu::MAX_CPUS];
    for (index, slot) in loads.iter_mut().enumerate() {
        *slot = LOAD[index].load(Ordering::Relaxed).min(u32::MAX as u64) as u32;
    }
    let Some(victim) = pick_victim(cpu, &loads, online) else {
        return ptr::null_mut();
    };
    let mut stolen = [0u64; RUN_QUEUE_CAPACITY];
    let count = {
        let Some(mut victim_queue) = QUEUES[victim as usize].try_lock() else {
            return ptr::null_mut();
        };
        let count = victim_queue.steal_half(&mut stolen, |id| {
            lookup(id).is_some_and(|thread| {
                // SAFETY: the table publishes live threads; affinity and on_cpu
                // are atomic. Never steal a thread that is still running.
                unsafe {
                    (*thread).affinity().contains(cpu)
                        && !(*thread).on_cpu.load(Ordering::Acquire)
                        && (*thread).state() == ThreadState::Runnable
                }
            })
        });
        // The victim's queue no longer holds these ids; account for them now.
        if count > 0 {
            LOAD[victim as usize].fetch_sub(count as u64, Ordering::Relaxed);
        }
        count
    };
    if count == 0 {
        return ptr::null_mut();
    }
    // The victim lock is released before taking our own. Between the two, the
    // ids are runnable but unlinked; a waker only touches `Blocked` threads,
    // so nothing can observe or duplicate them.
    let mut first: *mut Thread = ptr::null_mut();
    for &id in stolen.iter().take(count) {
        let Some(thread) = lookup(id) else {
            continue;
        };
        // The victim queue removed these ids but did not clear the flag; clear
        // it so the guarded enqueue below can link the thread on its new CPU.
        // SAFETY: the thread is live and the victim lock already released its
        // queue entry.
        unsafe { (*thread).on_queue.store(false, Ordering::Release) };
        if !enqueue(thread, cpu) && !enqueue(thread, victim) {
            // Both full: leave it running on its previous CPU. This cannot
            // happen under the global thread bound.
            warn!(target: "sched", "steal lost thread {} (no queue space)", id);
        } else if first.is_null() {
            first = thread;
        }
    }
    first
}

/// The per-CPU idle loop. Entered by the BSP idle thread and by APs.
///
/// `sti; hlt` is atomic against a wakeup: the interrupt is recognized after
/// `hlt` executes, so the CPU is woken immediately instead of sleeping through
/// the request.
pub fn idle_loop() -> ! {
    cpu::disable_interrupts();
    let cpu = percpu::cpu_id();
    let use_mwait = MWAIT.load(Ordering::Acquire);
    let wake_flag = smp::idle_flag_ptr(cpu);
    loop {
        // The idle thread can be entered by a direct switch while it was
        // halted, so it is the one context that must consume `previous` here
        // rather than in `schedule`'s post-switch path.
        note_previous();
        reap(percpu::current());
        if is_ready() && (percpu::take_resched() || queue_len(cpu) > 0) {
            schedule();
        }
        if use_mwait {
            // Arm the monitor before the final check. A reschedule sender
            // bumps `IDLE_FLAG` (Release) before sending the IPI, so either the
            // store or the IPI wakes us.
            // SAFETY: `monitor_mwait()` confirmed the feature and the address
            // is this CPU's own static flag.
            unsafe { cpu::monitor(wake_flag) };
            if queue_len(cpu) == 0 && !percpu::take_resched() {
                cpu::enable_interrupts();
                // SAFETY: feature checked above; any interrupt wakes `mwait`.
                unsafe { cpu::mwait() };
                cpu::disable_interrupts();
                continue;
            }
        }
        // `sti; hlt` is atomic against a wakeup: an interrupt arriving between
        // them is recognized after `hlt`, so the CPU does not sleep through it.
        cpu::enable_interrupts();
        cpu::hlt();
        cpu::disable_interrupts();
    }
}

/// The BSP idle thread entry.
extern "C" fn idle_entry() -> ! {
    idle_loop()
}

/// Allocate the idle thread and stack for application processor `index`.
pub fn alloc_ap_idle(index: u32, entry: extern "C" fn() -> !) -> Option<u64> {
    let slot = AP_IDLE.get(index as usize)?;
    let stack = stack::alloc(THREAD_STACK_SIZE)?;
    let top = stack.top;
    let idle = Arc::new(Thread::new(
        1 + u64::from(index),
        format!("idle{}", index),
        stack,
        entry,
        Class::Idle,
    ));
    idle.set_affinity(CpuSet::one(index));
    idle.set_state(ThreadState::Running);
    idle.last_cpu.store(index, Ordering::Relaxed);
    let pointer = Arc::as_ptr(&idle).cast_mut();
    publish(pointer);
    // SAFETY: only the CPU being brought up writes its own slot, before it is
    // marked online; no other CPU reads it.
    unsafe { *slot.get() = Some(idle) };
    Some(top)
}

/// Finish installing `index`'s idle thread in its per-CPU record.
pub fn attach_ap_idle(index: u32) -> Option<u64> {
    let slot = AP_IDLE.get(index as usize)?;
    // SAFETY: the same CPU wrote the slot in `alloc_ap_idle` and no other CPU
    // accesses it. The `Arc` lives in the static for the kernel lifetime.
    let (pointer, top, saved_rsp) = unsafe {
        let arc = (*slot.get()).as_ref()?;
        let pointer = Arc::as_ptr(arc).cast_mut();
        (pointer, (*pointer).stack.top, (*pointer).saved_rsp)
    };
    // SAFETY: `pointer` is the live idle thread owned by the slot above.
    unsafe {
        percpu::set_current(pointer);
        percpu::set_idle(pointer);
        percpu::set_kernel_stack(top);
    }
    gdt::set_rsp0(top);
    Some(saved_rsp)
}

impl Thread {
    /// Build the thread object that represents the already-running boot context.
    fn bootstrap(id: u64, name: String, stack_top: u64, class: Class) -> Self {
        Self {
            id,
            state: core::sync::atomic::AtomicU8::new(ThreadState::Runnable as u8),
            on_queue: AtomicBool::new(false),
            switched_out: AtomicBool::new(false),
            on_cpu: AtomicBool::new(true),
            affinity: AtomicU64::new(u64::MAX),
            last_cpu: core::sync::atomic::AtomicU32::new(0),
            name,
            stack: Stack {
                base: 0,
                top: stack_top,
                guard: 0,
            },
            saved_rsp: 0,
            process: core::ptr::null_mut(),
            fpu: crate::fpu::FpuSlot::new(),
            class,
            slice: slice_for(class),
            waited: 0,
            run_ticks: 0,
            interrupted: AtomicBool::new(false),
            exit_accounted: AtomicBool::new(false),
        }
    }

    /// Class used for selection after aging.
    fn effective_class(&self) -> Class {
        match self.class {
            Class::Normal if self.waited >= centaur_sched::AGING_TICKS => Class::Realtime,
            other => other,
        }
    }
}
