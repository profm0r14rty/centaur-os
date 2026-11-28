//! Lockdep-lite: a debug-only lock-order checker.
//!
//! The checker is compiled only with the `lockdep` feature. It records the lock
//! classes currently held by the CPU in a fixed stack and enforces three rules:
//!
//! 1. Lock classes must be acquired in increasing numeric order. Acquiring a
//!    class that is not greater than the innermost held class is reported as an
//!    order inversion, which is what a real AB/BA deadlock starts with.
//! 2. Sleeping (`block_current`, `sleep_until`) is forbidden while any tracked
//!    spin lock is held.
//! 3. A lock that is not interrupt-safe must not be acquired from interrupt
//!    context.
//!
//! The tracker is intentionally tiny and single-CPU; it is a development aid,
//! not a production lock. Its checks are O(1) and only run in lockdep builds.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::SyncUnsafeCell;

/// Maximum nesting depth the tracker records.
pub const MAX_HELD: usize = 16;

/// Lock classes in their global order. Lower values must be acquired first.
///
/// The table is the written audit required by Phase 10; not every class is
/// wired into a lock wrapper yet, so unused constants are intentional.
#[allow(dead_code)]
pub mod class {
    /// A per-CPU run queue.
    pub const SCHED: u8 = 10;
    /// The thread registry (spawn/reap only).
    pub const REGISTRY: u8 = 12;
    /// A thread's state / join lock.
    pub const THREAD: u8 = 20;
    /// Timer-wheel and sleep bookkeeping.
    pub const TIMER: u8 = 30;
    /// A sleeping mutex's ownership state.
    pub const MUTEX: u8 = 40;
    /// A semaphore's count and wait queue.
    pub const SEMAPHORE: u8 = 45;
    /// A condition variable's wait queue.
    pub const CONDVAR: u8 = 50;
    /// A generic wait queue.
    pub const WAITQUEUE: u8 = 55;
    /// One-shot initialisation state.
    pub const ONCE: u8 = 60;
    /// The global heap backing store.
    pub const HEAP: u8 = 65;
    /// The physical frame allocator.
    pub const FRAMES: u8 = 68;
    /// The address-space / page-table lock.
    pub const PAGING: u8 = 70;
    /// Cross-CPU TLB shootdown. The only lock held while waiting for an IPI.
    pub const TLB: u8 = 75;
    /// The console and logging locks.
    pub const CONSOLE: u8 = 80;
}

/// A detected lock-discipline violation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A lock was taken against the global order.
    Inversion {
        /// Class of the innermost lock already held.
        held: u8,
        /// Class of the lock being acquired.
        requested: u8,
    },
    /// Sleep attempted while a tracked spin lock was held.
    SleepingWhileHeld,
    /// An interrupt-unsafe lock was taken from interrupt context.
    IrqUnsafe {
        /// Class of the offending lock.
        class: u8,
    },
    /// The tracker's fixed stack overflowed.
    DepthExceeded,
}

impl Error {
    /// Short human-readable description.
    pub fn message(self) -> &'static str {
        match self {
            Error::Inversion { .. } => "lock-order inversion",
            Error::SleepingWhileHeld => "sleep while holding a spin lock",
            Error::IrqUnsafe { .. } => "IRQ-unsafe lock taken from interrupt context",
            Error::DepthExceeded => "lock nesting too deep",
        }
    }
}

struct Tracker {
    held: [u8; MAX_HELD],
    depth: usize,
    in_irq: bool,
}

impl Tracker {
    const fn new() -> Self {
        Self {
            held: [0; MAX_HELD],
            depth: 0,
            in_irq: false,
        }
    }
}

// SAFETY: only the boot CPU exists and every call is made with interrupts
// disabled by the lock wrapper that invokes it.
unsafe impl Sync for Tracker {}

static TRACKER: [SyncUnsafeCell<Tracker>; crate::percpu::MAX_CPUS] =
    [const { SyncUnsafeCell::new(Tracker::new()) }; crate::percpu::MAX_CPUS];

/// Set whether the current execution context is an interrupt handler.
pub fn set_irq(in_irq: bool) {
    // SAFETY: the tracker is only touched with interrupts disabled by the CPU
    // that owns it; Phase 4 has one CPU.
    unsafe {
        (*TRACKER[crate::percpu::cpu_index() as usize].get()).in_irq = in_irq;
    }
}

/// Record the acquisition of `class`.
pub fn enter(class: u8, irq_safe: bool) -> Result<(), Error> {
    // SAFETY: as in `set_irq`; the caller holds the interrupts-off critical
    // section that protects the tracked locks.
    let tracker = unsafe { &mut *TRACKER[crate::percpu::cpu_index() as usize].get() };
    if tracker.in_irq && !irq_safe {
        return Err(Error::IrqUnsafe { class });
    }
    if tracker.depth > 0 {
        let held = tracker.held[tracker.depth - 1];
        if class <= held {
            return Err(Error::Inversion {
                held,
                requested: class,
            });
        }
    }
    if tracker.depth == MAX_HELD {
        return Err(Error::DepthExceeded);
    }
    tracker.held[tracker.depth] = class;
    tracker.depth += 1;
    Ok(())
}

/// Record the release of `class`.
pub fn exit(class: u8) {
    // SAFETY: as in `enter`.
    let tracker = unsafe { &mut *TRACKER[crate::percpu::cpu_index() as usize].get() };
    if tracker.depth == 0 {
        return;
    }
    // Locks are released in reverse order; tolerate a mismatch by searching so
    // a diagnostic path can still unwind.
    if tracker.held[tracker.depth - 1] == class {
        tracker.depth -= 1;
        return;
    }
    if let Some(index) = tracker.held[..tracker.depth]
        .iter()
        .rposition(|held| *held == class)
    {
        tracker.depth = index;
    }
}

/// Check that the caller is not sleeping while holding a tracked spin lock.
pub fn check_sleep() -> Result<(), Error> {
    // SAFETY: as in `set_irq`.
    let tracker = unsafe { &*TRACKER[crate::percpu::cpu_index() as usize].get() };
    if tracker.depth == 0 {
        Ok(())
    } else {
        Err(Error::SleepingWhileHeld)
    }
}

/// Clear all tracking state (used by the self-test and after a panic report).
pub fn reset() {
    // SAFETY: as in `set_irq`.
    unsafe {
        let tracker = &mut *TRACKER[crate::percpu::cpu_index() as usize].get();
        tracker.held = [0; MAX_HELD];
        tracker.depth = 0;
        tracker.in_irq = false;
    }
}

/// Global "a lockdep violation has been reported" flag.
static VIOLATION: AtomicBool = AtomicBool::new(false);

/// Report an error once through the console and remember it.
pub fn report(error: Error) {
    if VIOLATION.swap(true, Ordering::AcqRel) {
        return;
    }
    crate::kprintln!("LOCKDEP: {} ({:?})", error.message(), error);
}

/// Deliberately create an inversion and verify that it is caught.
///
/// This is the gate's negative test: it proves the checker still detects the
/// class of bug it exists for.
#[cfg(feature = "qtest-lockdep")]
pub fn self_test() -> bool {
    reset();
    let first = enter(class::SCHED, true);
    let inversion = enter(class::THREAD, true);
    // `THREAD` (20) is *above* `SCHED` (10), so that pair is legal. Now take a
    // lower class while holding a higher one.
    exit(class::THREAD);
    let caught = matches!(enter(class::MUTEX, true), Ok(())) && {
        // Still holding SCHED and MUTEX; try a class below MUTEX.
        let result = enter(class::SEMAPHORE - 5, true);
        matches!(result, Err(Error::Inversion { .. }))
    };
    reset();
    let sleeping = {
        enter(class::MUTEX, true);
        let result = matches!(check_sleep(), Err(Error::SleepingWhileHeld));
        exit(class::MUTEX);
        result
    };
    reset();
    let irq = {
        set_irq(true);
        let result = matches!(enter(class::CONSOLE, false), Err(Error::IrqUnsafe { .. }));
        set_irq(false);
        result
    };
    first.is_ok() && inversion.is_ok() && caught && sleeping && irq
}
