//! Asynchronous wait lists for ring operations.
//!
//! Objects that can complete a ring operation (a channel end, a signal, a
//! socket, a futex bucket) keep an [`OpWaiters`] list of operation tokens next to
//! their thread wait queue. Every existing wake site already calls
//! `wake_all()`/`wake_one()` on the thread queue; it now calls the operation list
//! too. The result is that a state change either wakes a blocked thread or drives
//! a pending operation, and neither needs a thread of its own.
//!
//! Only thread context ever registers, removes, or wakes: the wake sites are
//! syscalls, the network service thread, and worker threads. That keeps the list
//! free of interrupt-context allocation.

use alloc::vec::Vec;

use centaur_lock::IrqSpinLock;

/// A list of operation tokens waiting for one object.
pub struct OpWaiters {
    tokens: IrqSpinLock<Vec<u64>>,
}

impl OpWaiters {
    /// Create an empty list.
    pub const fn new() -> Self {
        Self {
            tokens: IrqSpinLock::new(Vec::new()),
        }
    }

    /// Register `token` once. Re-registering an already waiting operation is
    /// harmless and is what makes the park/retry loop idempotent.
    pub fn register(&self, token: u64) {
        let mut tokens = self.tokens.lock();
        if !tokens.contains(&token) {
            tokens.push(token);
        }
    }

    /// Remove `token`, for example after a cancellation.
    pub fn remove(&self, token: u64) {
        let mut tokens = self.tokens.lock();
        tokens.retain(|&candidate| candidate != token);
    }

    /// Wake every waiting operation.
    pub fn wake_all(&self) {
        self.wake(usize::MAX);
    }

    /// Wake the oldest waiting operation.
    pub fn wake_one(&self) {
        self.wake(1);
    }

    /// Take up to `count` tokens and drive each one.
    fn wake(&self, count: usize) {
        let woken: Vec<u64> = {
            let mut tokens = self.tokens.lock();
            let take = count.min(tokens.len());
            tokens.drain(..take).collect()
        };
        for token in woken {
            crate::ring::op_ready(token);
        }
    }
}

impl Default for OpWaiters {
    fn default() -> Self {
        Self::new()
    }
}
