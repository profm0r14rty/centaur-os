//! Round-robin scheduler with three priority classes and timer-driven sleep.
//!
//! # Policy
//!
//! Selection is delegated to [`centaur_sched::pick_next`]: realtime threads
//! always beat normal threads, normal threads beat the idle loop, and threads
//! inside a class rotate round-robin. A normal thread that has been runnable for
//! [`centaur_sched::AGING_TICKS`] without being selected is aged into the
//! realtime class for selection, which bounds starvation.
//!
//! # Concurrency
//!
//! All run-queue state is protected by one [`IrqSpinLock`]. `schedule` never
//! allocates while it holds that lock: candidates are collected into a fixed
//! stack array and the run queue is pre-sized at boot. The actual `switch_to`
//! runs with the lock released and interrupts disabled; the incoming thread
//! resumes either at its trampoline (first run) or immediately after its own
//! `switch_to` call.
//!
//! # Sleep
//!
//! `sleep_until` inserts the thread into a four-level timer wheel keyed by
//! absolute timer ticks. [`on_tick`] advances the wheel, wakes expired threads,
//! charges the running thread's time slice, and asks for a reschedule when the
//! slice is exhausted or a higher-priority thread became runnable.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_sched::{pick_next, slice_for, Candidate, Class, TimerWheel};

use crate::mm::stack::{self, Stack};
use crate::thread::{self, Thread, ThreadState};
use crate::{cpu, gdt, percpu, timer};

/// Maximum number of kernel threads (including idle and the boot thread).
pub const MAX_THREADS: usize = 64;
/// Kernel stack size for a spawned thread.
pub const THREAD_STACK_SIZE: u64 = 32 * 1024;

/// Scheduler state.
struct Scheduler {
    threads: Vec<Arc<Thread>>,
    wheel: TimerWheel,
    now: u64,
    last_id: u64,
    next_id: u64,
}

// SAFETY: `Scheduler` is only accessed through `SCHED`'s interrupt-safe lock.
// The raw thread pointers refer to boxes that are never freed.
unsafe impl Send for Scheduler {}

static SCHED: IrqSpinLock<Option<Scheduler>> = IrqSpinLock::new(None);
/// Number of completed context switches, for diagnostics and tests.
static SWITCHES: AtomicU64 = AtomicU64::new(0);
/// Set once [`init`] succeeded.
static READY: AtomicU64 = AtomicU64::new(0);

/// Initialise the run queue, the boot thread, and this CPU's idle thread.
///
/// Must run after the heap, the page tables, the GDT/TSS, and the per-CPU
/// record are available. Returns `false` when a stack or box allocation fails.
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
    let idle_pointer = Arc::as_ptr(&idle).cast_mut();

    let mut boot = Thread::bootstrap(0, String::from("boot"), boot_top, Class::Normal);
    boot.state = ThreadState::Running;
    let boot = Arc::new(boot);
    let boot_pointer = Arc::as_ptr(&boot).cast_mut();

    let mut threads = Vec::with_capacity(MAX_THREADS);
    threads.push(boot);
    threads.push(idle);

    let scheduler = Scheduler {
        threads,
        wheel: TimerWheel::new(timer::ticks()),
        now: timer::ticks(),
        last_id: 0,
        next_id: 2,
    };
    // SAFETY: boot-time initialisation is single-threaded and interrupts are
    // still disabled (the timer is programmed but the IDT gate has not fired
    // yet in the normal boot order).
    unsafe {
        percpu::set_current(boot_pointer);
        percpu::set_idle(idle_pointer);
    }
    gdt::set_rsp0(boot_top);
    // SAFETY: the boot thread runs on the bootstrap stack, whose top is valid.
    unsafe { percpu::set_kernel_stack(boot_top) };
    *SCHED.lock() = Some(scheduler);
    READY.store(1, Ordering::Release);
    // SAFETY: the idle pointer was installed from a live boxed thread above.
    let idle_id = unsafe { (*percpu::idle()).id };
    info!(
        target: "sched",
        "scheduler ready on cpu {}: {} threads max, tick {} Hz, idle thread {}, classes realtime/normal/idle",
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

/// Spawn a kernel thread in the normal class.
pub fn spawn_kernel(name: &str, entry: extern "C" fn() -> !) -> Option<u64> {
    spawn(name, entry, Class::Normal)
}

/// Spawn a kernel thread in an explicit class.
pub fn spawn(name: &str, entry: extern "C" fn() -> !, class: Class) -> Option<u64> {
    let stack = stack::alloc(THREAD_STACK_SIZE)?;
    let boxed = Arc::new(Thread::new(0, String::from(name), stack, entry, class));
    let id = insert_thread(boxed)?;
    if class == Class::Realtime {
        percpu::request_resched();
    }
    Some(id)
}

/// Insert an already-constructed thread into the run queue and assign its id.
///
/// The thread must not yet have an id (`0`). Returns the assigned id, or `None`
/// when the run queue is full.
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
        scheduler.next_id += 1;
        // SAFETY: `pointer` refers to the `Arc` we are about to move into the
        // vector. Moving an `Arc` does not move its heap allocation, so the
        // pointer remains valid.
        let stored_name = unsafe {
            (*pointer).id = id;
            (*pointer).name.clone()
        };
        scheduler.threads.push(boxed);
        (id, stored_name)
    };
    info!(
        target: "sched",
        "spawned thread {} '{}' ({:?})",
        id,
        stored_name,
        class
    );
    Some(id)
}

/// Yield the CPU to the next runnable thread.
///
/// A yield inside a preemption-disable region is deferred: the request is
/// recorded and the next tick performs the switch.
pub fn yield_now() {
    if !is_ready() {
        return;
    }
    if percpu::preempt_disabled() {
        percpu::request_resched();
        return;
    }
    schedule();
}

/// Block the current thread until [`wake`] is called for it.
pub fn block_current() {
    if !is_ready() {
        return;
    }
    {
        let mut guard = SCHED.lock();
        let Some(scheduler) = guard.as_mut() else {
            return;
        };
        let current = percpu::current();
        if current.is_null() {
            return;
        }
        // SAFETY: the current pointer is a live thread owned by the scheduler.
        unsafe {
            (*current).state = ThreadState::Blocked;
            scheduler.last_id = (*current).id;
        }
    }
    schedule();
}

/// Mark a thread runnable.
pub fn wake(id: u64) {
    let mut guard = SCHED.lock();
    let Some(scheduler) = guard.as_mut() else {
        return;
    };
    if let Some(pointer) = find_thread(scheduler, id) {
        // SAFETY: `find_thread` returns a live thread owned by the scheduler.
        unsafe {
            if (*pointer).state == ThreadState::Blocked {
                (*pointer).state = ThreadState::Runnable;
                (*pointer).waited = 0;
            }
        }
        percpu::request_resched();
    }
}

/// Sleep until the absolute tick `deadline`.
pub fn sleep_until(deadline: u64) {
    if !is_ready() {
        return;
    }
    {
        let mut guard = SCHED.lock();
        let Some(scheduler) = guard.as_mut() else {
            return;
        };
        let current = percpu::current();
        if current.is_null() {
            return;
        }
        // SAFETY: `current` came from the per-CPU record and is a live thread.
        let id = unsafe { (*current).id };
        let now = scheduler.now.max(timer::ticks());
        if deadline <= now {
            return;
        }
        scheduler.wheel.insert(deadline, id);
        scheduler.last_id = id;
        // SAFETY: the current pointer is a live thread owned by the scheduler.
        unsafe {
            (*current).state = ThreadState::Blocked;
        }
    }
    schedule();
}

/// Sleep for at least `milliseconds`.
pub fn sleep_ms(milliseconds: u64) {
    sleep_ns(milliseconds.saturating_mul(1_000_000));
}

/// Sleep for at least `nanoseconds`.
///
/// The deadline is expressed in timer ticks (currently 1 ms), so the sleep is
/// rounded up to the next tick and never returns early.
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
        {
            let mut guard = SCHED.lock();
            if let Some(scheduler) = guard.as_mut() {
                let current = percpu::current();
                if !current.is_null() {
                    // SAFETY: the current pointer is a live thread owned by the
                    // scheduler. The stack is abandoned, not freed, because the
                    // switch still runs on it.
                    unsafe {
                        (*current).state = ThreadState::Dead;
                        scheduler.last_id = (*current).id;
                    }
                }
            }
        }
        schedule();
    }
    cpu::halt_loop()
}

/// Return the state of a thread, for tests and diagnostics.
pub fn state_of(id: u64) -> Option<ThreadState> {
    let guard = SCHED.lock();
    let scheduler = guard.as_ref()?;
    scheduler
        .threads
        .iter()
        .find(|thread| thread.id == id)
        .map(|thread| thread.state)
}

/// Number of live thread objects (including dead but unreaped ones).
pub fn thread_count() -> usize {
    SCHED
        .lock()
        .as_ref()
        .map_or(0, |scheduler| scheduler.threads.len())
}

/// Number of completed context switches.
pub fn switches() -> u64 {
    SWITCHES.load(Ordering::Acquire)
}

/// Called from the timer interrupt after the APIC EOI.
///
/// Charges the running thread's slice, ages runnable threads, expires sleepers,
/// and schedules when the slice ends or a higher class is waiting.
pub fn on_tick() {
    if !is_ready() {
        return;
    }
    let now = timer::ticks();
    let mut resched = false;
    {
        let mut guard = SCHED.lock();
        let Some(scheduler) = guard.as_mut() else {
            return;
        };
        if now > scheduler.now {
            for expired in scheduler.wheel.advance(now) {
                if let Some(pointer) = find_thread(scheduler, expired.id) {
                    // SAFETY: the wheel only stores ids of live threads.
                    unsafe {
                        if (*pointer).state == ThreadState::Blocked {
                            (*pointer).state = ThreadState::Runnable;
                            (*pointer).waited = 0;
                        }
                    }
                }
            }
            scheduler.now = now;
        }

        let current = percpu::current();
        if current.is_null() {
            return;
        }
        // SAFETY: the current pointer is a live thread, and the run-queue lock
        // is held while its scheduling fields are updated.
        let current_class = unsafe { (*current).effective_class() };
        // SAFETY: as above; the run-queue lock is still held.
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

        for thread in scheduler.threads.iter() {
            let pointer = Arc::as_ptr(thread).cast_mut();
            // SAFETY: the run-queue lock is held and each thread's address is
            // stable (the `Arc` lives in the scheduler's `Vec`), so the mutable
            // access below is exclusive.
            unsafe {
                if (*pointer).state == ThreadState::Runnable {
                    (*pointer).waited = (*pointer).waited.saturating_add(1);
                    if (*pointer).effective_class() < current_class {
                        resched = true;
                    }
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

/// Select and perform a context switch.
fn schedule() {
    let flags = cpu::read_flags();
    cpu::disable_interrupts();

    let current = percpu::current();
    if current.is_null() {
        cpu::write_flags(flags);
        return;
    }

    let mut candidates = [Candidate::new(0, Class::Idle, 0); MAX_THREADS];
    let mut count = 0;
    let outcome = {
        let mut guard = SCHED.lock();
        let Some(scheduler) = guard.as_mut() else {
            drop(guard);
            cpu::write_flags(flags);
            return;
        };
        for thread in scheduler.threads.iter() {
            if count == MAX_THREADS {
                break;
            }
            if thread.state.is_runnable() {
                candidates[count] = Candidate::new(thread.id, thread.class, thread.waited);
                count += 1;
            }
        }
        // SAFETY: `current` came from the per-CPU record and is a live thread.
        let current_id = unsafe { (*current).id };
        let chosen = pick_next(&candidates[..count], scheduler.last_id).or(
            // No runnable thread: the idle thread must be runnable, but be
            // defensive and keep the current thread if the queue is empty.
            if count == 0 { Some(current_id) } else { None },
        );
        let Some(chosen_id) = chosen else {
            drop(guard);
            cpu::write_flags(flags);
            return;
        };
        let Some(next) = find_thread(scheduler, chosen_id) else {
            drop(guard);
            cpu::write_flags(flags);
            return;
        };
        if next == current {
            scheduler.last_id = current_id;
            drop(guard);
            cpu::write_flags(flags);
            return;
        }

        // SAFETY: both pointers are live threads owned by the scheduler. The
        // state updates happen under the run-queue lock.
        unsafe {
            if (*current).state == ThreadState::Running {
                (*current).state = ThreadState::Runnable;
                if (*current).slice == 0 {
                    (*current).slice = slice_for((*current).class);
                }
            }
            (*next).state = ThreadState::Running;
            (*next).waited = 0;
            (*next).slice = slice_for((*next).class);
            scheduler.last_id = (*next).id;
            (next, (*next).cr3(), (*next).stack_top())
        }
    };

    let (next_pointer, next_cr3, next_top) = outcome;

    let current_cr3 = cpu::read_cr3() & !0xFFF;
    if current_cr3 != next_cr3 {
        cpu::write_cr3(next_cr3);
    }
    gdt::set_rsp0(next_top);
    // SAFETY: `next_top` is the incoming thread's kernel stack top, kept in
    // lockstep with `TSS.RSP0` so the syscall entry switches correctly.
    unsafe { percpu::set_kernel_stack(next_top) };
    // SAFETY: the scheduler lock is released, interrupts are disabled, and the
    // outgoing field belongs to the live current thread. `next_pointer` was
    // prepared by `Thread::new` or saved by a previous switch.
    unsafe {
        percpu::set_current(next_pointer);
        SWITCHES.fetch_add(1, Ordering::Relaxed);
        thread::switch(&mut (*current).saved_rsp, (*next_pointer).saved_rsp);
    }
    // Execution resumes here when this thread is selected again.
    cpu::write_flags(flags);
}

/// The per-CPU idle loop.
extern "C" fn idle_entry() -> ! {
    loop {
        cpu::hlt();
    }
}

/// Find a thread by id.
fn find_thread(scheduler: &mut Scheduler, id: u64) -> Option<*mut Thread> {
    scheduler
        .threads
        .iter()
        .find(|thread| thread.id == id)
        .map(|thread| Arc::as_ptr(thread).cast_mut())
}

impl Thread {
    /// Build the thread object that represents the already-running boot context.
    fn bootstrap(id: u64, name: String, stack_top: u64, class: Class) -> Self {
        Self {
            id,
            state: ThreadState::Runnable,
            name,
            stack: Stack {
                base: 0,
                top: stack_top,
                guard: 0,
            },
            saved_rsp: 0,
            process: core::ptr::null_mut(),
            fpu: thread::FpuArea::new(),
            class,
            slice: slice_for(class),
            waited: 0,
            run_ticks: 0,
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
