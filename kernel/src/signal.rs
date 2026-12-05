//! Manual-reset signal/event objects.
//!
//! A [`Signal`] is a boolean that wakes every waiter when it becomes set. It is
//! deliberately manual-reset: waiting does not clear it, so a broadcast reaches
//! all threads that were queued, and userland decides when to clear. This is the
//! primitive behind `signal_set`, `signal_clear`, and `signal_wait`.
//!
//! Waiter insertion and the block happen with interrupts disabled, exactly like
//! [`WaitQueue`](crate::sync::WaitQueue), so a `set` cannot slip between the
//! predicate check and the block and be lost.

use core::sync::atomic::{AtomicBool, Ordering};

use centaur_abi::Error;
use centaur_lock::{IrqSpinLock, WaitQueueState};

use crate::{cpu, sched, thread, timer};

/// A manual-reset signal/event.
pub struct Signal {
    signaled: AtomicBool,
    waiters: IrqSpinLock<WaitQueueState>,
    /// Ring operations waiting for the signal to be set.
    ops: crate::opwait::OpWaiters,
}

impl Signal {
    /// Create a clear signal.
    pub const fn new() -> Self {
        Self {
            signaled: AtomicBool::new(false),
            waiters: IrqSpinLock::new(WaitQueueState::new()),
            ops: crate::opwait::OpWaiters::new(),
        }
    }

    /// Set the signal and wake every waiter.
    pub fn set(&self) {
        let flags = cpu::read_flags();
        cpu::disable_interrupts();
        self.signaled.store(true, Ordering::Release);
        let waiters = self.waiters.lock().drain();
        for id in waiters {
            sched::wake(id);
        }
        self.ops.wake_all();
        cpu::write_flags(flags);
    }

    /// Register a thread for a multi-object wait.
    pub fn register_waiter(&self, id: u64) {
        self.waiters.lock().push(id);
    }

    /// Remove a thread registered by [`Signal::register_waiter`].
    pub fn unregister_waiter(&self, id: u64) {
        let _ = self.waiters.lock().remove(id);
    }

    /// Ring operations waiting for this signal.
    pub fn ops(&self) -> &crate::opwait::OpWaiters {
        &self.ops
    }

    /// Clear the signal.
    pub fn clear(&self) {
        self.signaled.store(false, Ordering::Release);
    }

    /// Whether the signal is currently set.
    pub fn is_set(&self) -> bool {
        self.signaled.load(Ordering::Acquire)
    }

    /// Wait until the signal is set.
    ///
    /// `timeout_ns == centaur_abi::IPC_INFINITE` waits forever; zero polls once.
    /// Returns `Ok(())` when the signal was (or became) set, and `ETIMEDOUT`
    /// when the deadline passed first. Waits do not clear the signal.
    pub fn wait(&self, timeout_ns: u64) -> Result<(), Error> {
        let deadline = deadline_for(timeout_ns);
        let id = thread::current_id();
        loop {
            let flags = cpu::read_flags();
            cpu::disable_interrupts();
            if self.signaled.load(Ordering::Acquire) {
                cpu::write_flags(flags);
                return Ok(());
            }
            if deadline.is_some_and(|deadline| sched::now_ticks() >= deadline) {
                cpu::write_flags(flags);
                return Err(Error::Etimeout);
            }
            {
                let mut queue = self.waiters.lock();
                queue.push(id);
                // Re-check after publishing the waiter. `set` stores the flag
                // before draining under this same lock, so either it sees this
                // id or this check sees the flag; neither can be lost on SMP.
                if self.signaled.load(Ordering::Acquire) {
                    queue.remove(id);
                    cpu::write_flags(flags);
                    return Ok(());
                }
            }
            match deadline {
                Some(deadline) => sched::sleep_until(deadline),
                None => sched::block_current(),
            }
            let still_queued = self.waiters.lock().remove(id);
            let signaled = self.signaled.load(Ordering::Acquire);
            cpu::write_flags(flags);
            if thread::interrupted() {
                return Err(Error::Eintr);
            }
            if still_queued {
                if signaled {
                    return Ok(());
                }
                return Err(Error::Etimeout);
            }
            // Woken by `set`: loop and re-check the predicate.
        }
    }
}

impl Default for Signal {
    fn default() -> Self {
        Self::new()
    }
}

/// Convert a nanosecond timeout into an absolute tick deadline.
fn deadline_for(timeout_ns: u64) -> Option<u64> {
    if timeout_ns == centaur_abi::IPC_INFINITE {
        return None;
    }
    let hz = u64::from(timer::tick_hz().max(1));
    let ticks = timeout_ns.saturating_mul(hz).div_ceil(1_000_000_000);
    Some(sched::now_ticks().saturating_add(ticks))
}

/// Signal used by the self-test.
#[cfg(feature = "selftest")]
static TEST_SIGNAL: Signal = Signal::new();
/// Set by the signal worker before it exits.
#[cfg(feature = "selftest")]
static SIGNAL_DONE: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "selftest")]
extern "C" fn signal_worker() -> ! {
    let result = TEST_SIGNAL.wait(centaur_abi::IPC_INFINITE);
    SIGNAL_DONE.store(result.is_ok(), Ordering::Release);
    thread::exit_current()
}

/// Run the signal self-test. Returns `true` when every check passes.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let mut passed = true;

    // Already set: wait returns immediately and does not clear.
    TEST_SIGNAL.set();
    passed &= TEST_SIGNAL.wait(0).is_ok();
    passed &= TEST_SIGNAL.is_set();
    TEST_SIGNAL.clear();
    passed &= !TEST_SIGNAL.is_set();

    // A blocked waiter is woken by set.
    SIGNAL_DONE.store(false, Ordering::Release);
    if timer::tick_hz() > 0 {
        if sched::spawn("signal-wait", signal_worker, centaur_sched::Class::Normal).is_none() {
            return false;
        }
        sched::sleep_ms(10);
        TEST_SIGNAL.set();
        let mut spins = 0u32;
        while !SIGNAL_DONE.load(Ordering::Acquire) && spins < 10_000 {
            sched::yield_now();
            spins += 1;
        }
        passed &= SIGNAL_DONE.load(Ordering::Acquire);

        // A finite timeout reports ETIMEDOUT without hanging.
        TEST_SIGNAL.clear();
        passed &= TEST_SIGNAL.wait(10_000_000) == Err(Error::Etimeout);
    }

    // Leave the object clear for a later boot stage.
    TEST_SIGNAL.clear();
    if passed {
        crate::kqtest!("QTEST: signal ok");
    }
    passed
}
