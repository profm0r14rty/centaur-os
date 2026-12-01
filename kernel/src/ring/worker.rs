//! Worker contexts for asynchronous ring operations.
//!
//! Two kernel threads run the operations that may sleep or take a sleeping
//! lock: filesystem reads that miss the page cache and block-device transfers.
//! Everything else is completed by the context that resolves it.
//!
//! Every queue here is preallocated at boot. The producers are thread contexts
//! (a syscall, the network service thread, a worker) and the timer interrupt, so
//! no push may allocate, and no push may fail while the global pending budget
//! holds: the work queue is sized to that budget.

use alloc::collections::VecDeque;
use alloc::sync::Arc;

use centaur_lock::IrqSpinLock;

use crate::ring::{self, ChainRuntime, MAX_PENDING_OPS};
use crate::sync::WaitQueue;
use crate::{sched, timer};

/// One item of work.
enum Work {
    /// Run a pending operation.
    Operation(u64),
    /// Admit the next member of a linked chain.
    Chain(Arc<ChainRuntime>),
}

/// Operations and chain steps waiting for a worker.
static WORK: IrqSpinLock<VecDeque<Work>> = IrqSpinLock::new(VecDeque::new());
/// Operations whose deadline expired in the timer interrupt.
static DUE: IrqSpinLock<VecDeque<u64>> = IrqSpinLock::new(VecDeque::new());
/// Chains whose deadline expired in the timer interrupt.
static DUE_CHAINS: IrqSpinLock<VecDeque<Arc<ChainRuntime>>> = IrqSpinLock::new(VecDeque::new());
/// Woken when work arrives.
static WAKE: WaitQueue = WaitQueue::new();
/// Set once the worker threads exist.
static STARTED: IrqSpinLock<bool> = IrqSpinLock::new(false);

/// Queue an operation.
pub(crate) fn push(token: u64) -> bool {
    {
        let mut work = WORK.lock();
        if work.len() >= MAX_PENDING_OPS as usize {
            return false;
        }
        work.push_back(Work::Operation(token));
    }
    WAKE.wake_one();
    true
}

/// Queue a chain step.
pub(crate) fn push_chain(chain: Arc<ChainRuntime>) {
    {
        let mut work = WORK.lock();
        if work.len() >= MAX_PENDING_OPS as usize {
            // The chain loses a step rather than corrupting the queue; the
            // member's completion is posted by the next deadline or cancel.
            return;
        }
        work.push_back(Work::Chain(chain));
    }
    WAKE.wake_one();
}

/// Queue expired deadlines. Runs in the timer interrupt.
pub(crate) fn queue_due(tokens: alloc::vec::Vec<u64>, chains: alloc::vec::Vec<Arc<ChainRuntime>>) {
    {
        let mut due = DUE.lock();
        for token in tokens {
            if due.len() >= MAX_PENDING_OPS as usize {
                break;
            }
            due.push_back(token);
        }
    }
    {
        let mut due = DUE_CHAINS.lock();
        for chain in chains {
            due.push_back(chain);
        }
    }
}

/// Wake a worker after the interrupt queued deadlines.
pub(crate) fn wake() {
    WAKE.wake_one();
}

/// Complete every operation whose deadline expired. Thread context.
pub(crate) fn drain_due() {
    loop {
        let token = {
            let mut due = DUE.lock();
            match due.pop_front() {
                Some(token) => token,
                None => break,
            }
        };
        ring::expire(token);
    }
    loop {
        let chain = {
            let mut due = DUE_CHAINS.lock();
            match due.pop_front() {
                Some(chain) => chain,
                None => break,
            }
        };
        ring::expire_chain(&chain);
    }
}

/// Start the worker threads. Returns `false` when a thread cannot be created.
pub(crate) fn start() -> bool {
    {
        let mut started = STARTED.lock();
        if *started {
            return true;
        }
        // Preallocate so a push from an interrupt-disabled context never
        // allocates.
        WORK.lock().reserve(MAX_PENDING_OPS as usize);
        DUE.lock().reserve(MAX_PENDING_OPS as usize);
        DUE_CHAINS.lock().reserve(256);
        *started = true;
    }
    sched::spawn_kernel("io-worker/0", worker_zero).is_some()
        && sched::spawn_kernel("io-worker/1", worker_one).is_some()
}

extern "C" fn worker_zero() -> ! {
    run_loop()
}

extern "C" fn worker_one() -> ! {
    run_loop()
}

fn run_loop() -> ! {
    loop {
        drain_due();
        let work = {
            let mut queue = WORK.lock();
            queue.pop_front()
        };
        match work {
            Some(Work::Operation(token)) => ring::run_queued(token),
            Some(Work::Chain(chain)) => chain.advance(),
            None => {
                // One tick: a lost wakeup delays a timeout by a millisecond
                // rather than hanging it.
                let deadline = timer::ticks().saturating_add(1);
                WAKE.wait_timeout(deadline);
            }
        }
    }
}
