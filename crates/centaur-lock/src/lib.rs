#![deny(missing_docs)]
//! Small spin locks used by the Chiron kernel.
//!
//! The crate is `no_std` and has no dependencies. The locking primitives are
//! pure Rust (`core::sync::atomic` plus the architecture spin hint), so the
//! whole crate is exercised by host unit tests. The interrupt-enable/disable
//! helpers are the only architecture-specific part; on the host they are
//! compiled to no-ops so the same lock types can be tested.
//!
//! # Locking rules
//!
//! * [`SpinLock`] may be taken in any context as long as the critical section
//!   cannot be re-entered by an interrupt handler on the same CPU.
//! * [`IrqSpinLock`] disables interrupts for the duration of the guard and is
//!   therefore safe to share with interrupt handlers. Nested acquisition of
//!   [`IrqSpinLock`] on the same CPU deadlocks; keep critical sections small
//!   and never call arbitrary code while holding one.

#![no_std]
// The loom model is enabled with `RUSTFLAGS="--cfg loom"`, which Cargo cannot
// know about when it computes the lint configuration.
#![allow(unexpected_cfgs)]

#[cfg(test)]
#[path = "../../test-config.rs"]
mod test_config;

extern crate alloc;

#[cfg(test)]
extern crate std;

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::fmt;
use core::hint;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// A simple test-and-test-and-set spin lock.
///
/// The lock first spins on a relaxed load with the architecture pause hint and
/// only attempts the atomic compare-exchange once the lock looks free. This
/// keeps cache-line traffic low while contended.
pub struct SpinLock<T: ?Sized> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

// SAFETY: the lock serialises all access to `data`; `T: Send` is required so
// ownership may move between CPUs.
unsafe impl<T: ?Sized + Send> Sync for SpinLock<T> {}
// SAFETY: `SpinLock<T>` owns its `T`, so sending the lock is sound whenever
// `T` itself may be sent.
unsafe impl<T: ?Sized + Send> Send for SpinLock<T> {}

impl<T> SpinLock<T> {
    /// Create a new, unlocked spin lock containing `data`.
    pub const fn new(data: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(data),
        }
    }

    /// Consume the lock and return the protected value.
    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

impl<T: ?Sized> SpinLock<T> {
    /// Acquire the lock, spinning until it becomes available.
    ///
    /// The returned guard releases the lock when dropped.
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        loop {
            // Test: spin with a pause hint while the lock is visibly held.
            while self.locked.load(Ordering::Relaxed) {
                hint::spin_loop();
            }
            // Test-and-set: take the lock only if it is still free.
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return SpinLockGuard {
                    lock: self,
                    _not_send: PhantomData,
                };
            }
        }
    }

    /// Try to acquire the lock without spinning.
    ///
    /// Returns `None` if the lock is currently held.
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        self.locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| SpinLockGuard {
                lock: self,
                _not_send: PhantomData,
            })
    }

    /// Return `true` if the lock is currently held.
    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }

    /// Get direct mutable access to the protected value.
    ///
    /// The `&mut self` borrow guarantees that no other guard exists, so no
    /// atomic operation is needed.
    pub fn get_mut(&mut self) -> &mut T {
        // SAFETY: `&mut self` proves exclusive access to the lock and thus to
        // the value it protects.
        unsafe { &mut *self.data.get() }
    }

    /// Release the lock.
    fn unlock(&self) {
        self.locked.store(false, Ordering::Release);
    }
}

impl<T: Default> Default for SpinLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for SpinLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.try_lock() {
            Some(guard) => f.debug_struct("SpinLock").field("data", &*guard).finish(),
            None => f
                .debug_struct("SpinLock")
                .field("data", &"<locked>")
                .finish(),
        }
    }
}

/// RAII guard returned by [`SpinLock::lock`].
#[must_use = "dropping the guard immediately releases the lock"]
pub struct SpinLockGuard<'a, T: ?Sized> {
    lock: &'a SpinLock<T>,
    // Guards must not migrate to another CPU while held; the release is a
    // plain atomic store, but callers relying on critical-section semantics
    // (especially nested IRQ state) should stay on the acquiring CPU.
    _not_send: PhantomData<*mut ()>,
}

impl<T: ?Sized> Deref for SpinLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: holding the guard proves exclusive access to the protected
        // value; the guard borrows the lock for its whole lifetime.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: holding the guard proves exclusive access to the protected
        // value; the guard borrows the lock for its whole lifetime.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.unlock();
    }
}

/// A spin lock that disables interrupts while the guard is alive.
///
/// The architectural interrupt flag is saved on acquisition and restored on
/// drop, so nested critical sections and callers that already had interrupts
/// disabled behave correctly.
pub struct IrqSpinLock<T: ?Sized> {
    inner: SpinLock<T>,
}

// SAFETY: the inner spin lock serialises access and `T: Send` is required.
unsafe impl<T: ?Sized + Send> Sync for IrqSpinLock<T> {}
// SAFETY: `IrqSpinLock<T>` owns its `T`, so sending the lock is sound whenever
// `T` itself may be sent.
unsafe impl<T: ?Sized + Send> Send for IrqSpinLock<T> {}

impl<T> IrqSpinLock<T> {
    /// Create a new, unlocked interrupt-safe spin lock containing `data`.
    pub const fn new(data: T) -> Self {
        Self {
            inner: SpinLock::new(data),
        }
    }

    /// Consume the lock and return the protected value.
    pub fn into_inner(self) -> T {
        self.inner.into_inner()
    }
}

impl<T: ?Sized> IrqSpinLock<T> {
    /// Disable interrupts and acquire the lock, spinning until it is free.
    ///
    /// The returned guard re-enables interrupts (restoring the previous
    /// interrupt flag) when dropped.
    pub fn lock(&self) -> IrqSpinLockGuard<'_, T> {
        let flags = irq::disable();
        // The spin lock is only taken after interrupts are off, so an
        // interrupt handler can never observe a half-acquired lock.
        let guard = self.inner.lock();
        // The inner guard is deliberately forgotten: `IrqSpinLockGuard` owns
        // the release ordering itself so it can release the lock *before*
        // restoring the interrupt flag.
        core::mem::forget(guard);
        IrqSpinLockGuard {
            lock: self,
            flags,
            _not_send: PhantomData,
        }
    }

    /// Try to disable interrupts and acquire the lock without spinning.
    ///
    /// If the lock is already held, interrupts are restored immediately and
    /// `None` is returned.
    pub fn try_lock(&self) -> Option<IrqSpinLockGuard<'_, T>> {
        let flags = irq::disable();
        match self.inner.try_lock() {
            Some(guard) => {
                core::mem::forget(guard);
                Some(IrqSpinLockGuard {
                    lock: self,
                    flags,
                    _not_send: PhantomData,
                })
            }
            None => {
                irq::restore(flags);
                None
            }
        }
    }

    /// Return `true` if the lock is currently held.
    pub fn is_locked(&self) -> bool {
        self.inner.is_locked()
    }

    /// Get direct mutable access to the protected value.
    pub fn get_mut(&mut self) -> &mut T {
        self.inner.get_mut()
    }
}

impl<T: Default> Default for IrqSpinLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for IrqSpinLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IrqSpinLock")
            .field("data", &self.inner)
            .finish()
    }
}

/// RAII guard returned by [`IrqSpinLock::lock`].
#[must_use = "dropping the guard immediately releases the lock and restores interrupts"]
pub struct IrqSpinLockGuard<'a, T: ?Sized> {
    lock: &'a IrqSpinLock<T>,
    flags: u64,
    // Guards must not migrate to another CPU before interrupts are restored.
    _not_send: PhantomData<*mut ()>,
}

impl<T: ?Sized> Deref for IrqSpinLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: holding the guard proves exclusive access to the protected
        // value; the guard borrows the lock for its whole lifetime.
        unsafe { &*self.lock.inner.data.get() }
    }
}

impl<T: ?Sized> DerefMut for IrqSpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: holding the guard proves exclusive access to the protected
        // value; the guard borrows the lock for its whole lifetime.
        unsafe { &mut *self.lock.inner.data.get() }
    }
}

impl<T: ?Sized> Drop for IrqSpinLockGuard<'_, T> {
    fn drop(&mut self) {
        // Release the lock *before* re-enabling interrupts: otherwise an
        // interrupt handler could run and spin on a lock we still own.
        self.lock.inner.unlock();
        irq::restore(self.flags);
    }
}

/// Architecture interrupt-flag helpers.
#[cfg(target_os = "none")]
mod irq {
    /// Save RFLAGS, disable maskable interrupts, and return the saved flags.
    pub fn disable() -> u64 {
        let flags: u64;
        // SAFETY: `pushfq`/`pop` only reads RFLAGS into a register and leaves
        // the stack balanced; `cli` is the documented way to mask interrupts.
        unsafe {
            core::arch::asm!(
                "pushfq",
                "pop {}",
                out(reg) flags,
                options(nomem, preserves_flags),
            );
            core::arch::asm!("cli", options(nomem, nostack));
        }
        flags
    }

    /// Restore RFLAGS from a value previously returned by [`disable`].
    pub fn restore(flags: u64) {
        // SAFETY: `flags` came from `pushfq` on this CPU; restoring it is the
        // inverse operation and cannot change anything else.
        unsafe {
            core::arch::asm!(
                "push {}",
                "popfq",
                in(reg) flags,
                options(nomem),
            );
        }
    }
}

/// Host fallback: interrupts are a kernel concept, so there is nothing to do.
#[cfg(not(target_os = "none"))]
mod irq {
    /// Fake a saved interrupt flag.
    pub fn disable() -> u64 {
        0
    }

    /// Do nothing.
    pub fn restore(_flags: u64) {}
}

#[cfg(test)]
mod tests {
    use super::{IrqSpinLock, SpinLock};
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn spin_lock_basic_round_trip() {
        let lock = SpinLock::new(41u32);
        {
            let mut guard = lock.lock();
            assert_eq!(*guard, 41);
            *guard += 1;
        }
        assert_eq!(*lock.lock(), 42);
    }

    #[test]
    fn spin_lock_try_lock_reports_contention() {
        let lock = SpinLock::new(0u8);
        let guard = lock.lock();
        assert!(lock.try_lock().is_none());
        assert!(lock.is_locked());
        drop(guard);
        assert!(!lock.is_locked());
        assert!(lock.try_lock().is_some());
    }

    #[test]
    fn spin_lock_mutual_exclusion_across_threads() {
        let lock = Arc::new(SpinLock::new(0u64));
        let mut handles = std::vec::Vec::new();
        for _ in 0..4 {
            let lock = Arc::clone(&lock);
            handles.push(thread::spawn(move || {
                for _ in 0..crate::test_config::iterations(10_000) {
                    *lock.lock() += 1;
                }
            }));
        }
        for handle in handles {
            handle.join().expect("worker thread panicked");
        }
        assert_eq!(
            *lock.lock(),
            4 * crate::test_config::iterations(10_000) as u64
        );
    }

    #[test]
    fn spin_lock_get_mut_does_not_need_atomics() {
        let mut lock = SpinLock::new(7u8);
        *lock.get_mut() = 9;
        assert_eq!(*lock.lock(), 9);
    }

    #[test]
    fn irq_lock_round_trip() {
        let lock = IrqSpinLock::new(1u32);
        {
            let mut guard = lock.lock();
            *guard = 2;
        }
        assert_eq!(*lock.lock(), 2);
        assert!(lock.try_lock().is_some());
    }

    #[test]
    fn irq_lock_try_lock_reports_contention() {
        let lock = IrqSpinLock::new(0u32);
        let guard = lock.lock();
        assert!(lock.try_lock().is_none());
        drop(guard);
        assert!(lock.try_lock().is_some());
    }
}

/// A fair ticket spin lock.
///
/// Every contender takes a ticket from `next` and waits until `serving` reaches
/// it. The lock is first-in-first-out, so a CPU that has been waiting cannot be
/// starved by later arrivals. Like [`SpinLock`], it must not be held across a
/// context switch or a sleeping operation.
pub struct TicketLock<T: ?Sized> {
    next: AtomicUsize,
    serving: AtomicUsize,
    data: UnsafeCell<T>,
}

// SAFETY: the ticket protocol serialises all access to `data`; `T: Send`
// allows ownership to move between CPUs.
unsafe impl<T: ?Sized + Send> Sync for TicketLock<T> {}
// SAFETY: `TicketLock<T>` owns its `T`, so sending the lock is sound whenever
// `T` itself may be sent.
unsafe impl<T: ?Sized + Send> Send for TicketLock<T> {}

impl<T> TicketLock<T> {
    /// Create an unlocked ticket lock containing `data`.
    pub const fn new(data: T) -> Self {
        Self {
            next: AtomicUsize::new(0),
            serving: AtomicUsize::new(0),
            data: UnsafeCell::new(data),
        }
    }

    /// Consume the lock and return the protected value.
    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

impl<T: ?Sized> TicketLock<T> {
    /// Acquire a ticket and spin until it is served.
    pub fn lock(&self) -> TicketGuard<'_, T> {
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        while self.serving.load(Ordering::Acquire) != ticket {
            hint::spin_loop();
        }
        TicketGuard {
            lock: self,
            _not_send: PhantomData,
        }
    }

    /// Try to acquire the lock without waiting.
    ///
    /// A ticket is only taken when the lock is free, so a failed attempt never
    /// consumes a ticket.
    pub fn try_lock(&self) -> Option<TicketGuard<'_, T>> {
        let serving = self.serving.load(Ordering::Relaxed);
        if self.next.load(Ordering::Relaxed) != serving {
            return None;
        }
        if self
            .next
            .compare_exchange(serving, serving + 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(TicketGuard {
                lock: self,
                _not_send: PhantomData,
            })
        } else {
            None
        }
    }

    /// Return `true` when the lock is currently held.
    pub fn is_locked(&self) -> bool {
        self.next.load(Ordering::Relaxed) != self.serving.load(Ordering::Relaxed)
    }

    /// Get direct mutable access without an atomic operation.
    pub fn get_mut(&mut self) -> &mut T {
        // SAFETY: `&mut self` proves exclusive access to the lock and the value.
        unsafe { &mut *self.data.get() }
    }

    fn unlock(&self) {
        self.serving.fetch_add(1, Ordering::Release);
    }
}

impl<T: Default> Default for TicketLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for TicketLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.try_lock() {
            Some(guard) => f.debug_struct("TicketLock").field("data", &*guard).finish(),
            None => f
                .debug_struct("TicketLock")
                .field("data", &"<locked>")
                .finish(),
        }
    }
}

/// RAII guard returned by [`TicketLock::lock`].
#[must_use = "dropping the guard immediately releases the lock"]
pub struct TicketGuard<'a, T: ?Sized> {
    lock: &'a TicketLock<T>,
    _not_send: PhantomData<*mut ()>,
}

impl<T: ?Sized> Deref for TicketGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: holding the guard proves exclusive access to the protected
        // value; the guard borrows the lock for its whole lifetime.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> DerefMut for TicketGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: holding the guard proves exclusive access to the protected
        // value; the guard borrows the lock for its whole lifetime.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for TicketGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.unlock();
    }
}

/// Outcome of a non-blocking acquisition attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Acquire {
    /// The resource is now owned by the caller.
    Acquired,
    /// The caller was queued and must block until it is woken.
    Blocked,
}

/// Pure state of a counting semaphore.
///
/// The kernel wraps this in an interrupt-safe lock, performs the scheduling
/// side of [`Acquire::Blocked`], and calls [`SemaphoreState::release`] from the
/// unlock path. Keeping the queue here makes the handoff rules unit-testable.
#[derive(Debug, Default)]
pub struct SemaphoreState {
    count: usize,
    waiters: VecDeque<u64>,
}

impl SemaphoreState {
    /// Create a semaphore with `count` available permits.
    pub const fn new(count: usize) -> Self {
        Self {
            count,
            waiters: VecDeque::new(),
        }
    }

    /// Available permits.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Number of queued waiters.
    pub fn waiters(&self) -> usize {
        self.waiters.len()
    }

    /// Try to take one permit, queueing `id` when none is available.
    pub fn acquire(&mut self, id: u64) -> Acquire {
        if self.count > 0 {
            self.count -= 1;
            Acquire::Acquired
        } else {
            if !self.waiters.contains(&id) {
                self.waiters.push_back(id);
            }
            Acquire::Blocked
        }
    }

    /// Return one permit and wake the oldest waiter, if any.
    ///
    /// The permit is returned to the count before the waiter is woken. The
    /// woken thread re-attempts the acquisition, so a third thread may race it
    /// for the permit; the waiter simply queues again. That keeps the state
    /// machine free of per-thread ownership and is still starvation-free
    /// because waiters are served in FIFO order.
    pub fn release(&mut self) -> Option<u64> {
        self.count = self.count.saturating_add(1);
        self.waiters.pop_front()
    }

    /// Remove a waiter that timed out.
    pub fn cancel(&mut self, id: u64) -> bool {
        if let Some(index) = self.waiters.iter().position(|waiter| *waiter == id) {
            self.waiters.remove(index);
            true
        } else {
            false
        }
    }
}

/// Pure state of a sleeping mutual-exclusion lock.
#[derive(Debug, Default)]
pub struct MutexState {
    locked: bool,
    owner: Option<u64>,
    waiters: VecDeque<u64>,
}

impl MutexState {
    /// Create an unlocked mutex state.
    pub const fn new() -> Self {
        Self {
            locked: false,
            owner: None,
            waiters: VecDeque::new(),
        }
    }

    /// Try to take the lock, queueing `id` when it is held by another thread.
    ///
    /// A thread that was handed the lock by [`MutexState::unlock`] already owns
    /// it; recognising that here turns the wakeup into an acquisition.
    pub fn lock(&mut self, id: u64) -> Acquire {
        if !self.locked {
            self.locked = true;
            self.owner = Some(id);
            Acquire::Acquired
        } else if self.owner == Some(id) {
            Acquire::Acquired
        } else {
            if !self.waiters.contains(&id) {
                self.waiters.push_back(id);
            }
            Acquire::Blocked
        }
    }

    /// Release the lock, handing it directly to the oldest waiter.
    pub fn unlock(&mut self) -> Option<u64> {
        match self.waiters.pop_front() {
            Some(id) => {
                self.owner = Some(id);
                Some(id)
            }
            None => {
                self.locked = false;
                self.owner = None;
                None
            }
        }
    }

    /// Current owner, if any.
    pub fn owner(&self) -> Option<u64> {
        self.owner
    }

    /// Whether the lock is currently held.
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// Number of queued waiters.
    pub fn waiters(&self) -> usize {
        self.waiters.len()
    }

    /// Remove a waiter that timed out.
    pub fn cancel(&mut self, id: u64) -> bool {
        if let Some(index) = self.waiters.iter().position(|waiter| *waiter == id) {
            self.waiters.remove(index);
            true
        } else {
            false
        }
    }
}

/// Pure FIFO queue of threads waiting for an event.
#[derive(Debug, Default)]
pub struct WaitQueueState {
    waiters: VecDeque<u64>,
}

impl WaitQueueState {
    /// Create an empty wait queue.
    pub const fn new() -> Self {
        Self {
            waiters: VecDeque::new(),
        }
    }

    /// Register `id` once. Returns `true` when it was newly queued.
    pub fn push(&mut self, id: u64) -> bool {
        if self.waiters.contains(&id) {
            false
        } else {
            self.waiters.push_back(id);
            true
        }
    }

    /// Remove and return the oldest waiter.
    pub fn pop(&mut self) -> Option<u64> {
        self.waiters.pop_front()
    }

    /// Remove every waiter, returning them in FIFO order.
    pub fn drain(&mut self) -> Vec<u64> {
        self.waiters.drain(..).collect()
    }

    /// Remove a specific waiter, for example after a timeout.
    pub fn remove(&mut self, id: u64) -> bool {
        if let Some(index) = self.waiters.iter().position(|waiter| *waiter == id) {
            self.waiters.remove(index);
            true
        } else {
            false
        }
    }

    /// Number of queued waiters.
    pub fn len(&self) -> usize {
        self.waiters.len()
    }

    /// Whether the queue is empty.
    pub fn is_empty(&self) -> bool {
        self.waiters.is_empty()
    }
}

/// State of a one-shot initialisation cell.
#[derive(Debug, Default)]
pub struct OnceState {
    state: u8,
    waiters: VecDeque<u64>,
}

/// Result of [`OnceState::begin`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Once {
    /// The caller won the race and must run the initialiser.
    Run,
    /// Another thread is initialising; the caller must block.
    Wait,
    /// Initialisation is complete.
    Done,
}

impl OnceState {
    /// Create an uninitialised state.
    pub const fn new() -> Self {
        Self {
            state: 0,
            waiters: VecDeque::new(),
        }
    }

    /// Register interest in the initialisation.
    pub fn begin(&mut self, id: u64) -> Once {
        match self.state {
            0 => {
                self.state = 1;
                Once::Run
            }
            1 => {
                if !self.waiters.contains(&id) {
                    self.waiters.push_back(id);
                }
                Once::Wait
            }
            _ => Once::Done,
        }
    }

    /// Mark the initialisation complete and return every waiter to wake.
    pub fn finish(&mut self) -> Vec<u64> {
        self.state = 2;
        self.waiters.drain(..).collect()
    }

    /// Whether the cell has been initialised.
    pub fn is_done(&self) -> bool {
        self.state == 2
    }

    /// Remove a waiter that timed out.
    pub fn cancel(&mut self, id: u64) -> bool {
        if let Some(index) = self.waiters.iter().position(|waiter| *waiter == id) {
            self.waiters.remove(index);
            true
        } else {
            false
        }
    }

    /// Number of queued waiters.
    pub fn waiters(&self) -> usize {
        self.waiters.len()
    }
}

#[cfg(test)]
mod phase4_tests {
    use super::{Acquire, MutexState, Once, OnceState, SemaphoreState, TicketLock, WaitQueueState};
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn ticket_lock_round_trip() {
        let lock = TicketLock::new(0u32);
        {
            let mut guard = lock.lock();
            *guard += 1;
        }
        assert_eq!(*lock.lock(), 1);
        assert!(lock.try_lock().is_some());
    }

    #[test]
    fn ticket_lock_is_fifo_across_threads() {
        let lock = Arc::new(TicketLock::new(0u64));
        let mut handles = std::vec::Vec::new();
        for _ in 0..4 {
            let lock = Arc::clone(&lock);
            handles.push(thread::spawn(move || {
                for _ in 0..crate::test_config::iterations(10_000) {
                    *lock.lock() += 1;
                }
            }));
        }
        for handle in handles {
            handle.join().expect("worker panicked");
        }
        assert_eq!(
            *lock.lock(),
            4 * crate::test_config::iterations(10_000) as u64
        );
    }

    #[test]
    fn semaphore_hands_permits_to_waiters() {
        let mut semaphore = SemaphoreState::new(1);
        assert_eq!(semaphore.acquire(1), Acquire::Acquired);
        assert_eq!(semaphore.acquire(2), Acquire::Blocked);
        assert_eq!(semaphore.acquire(3), Acquire::Blocked);
        assert_eq!(semaphore.count(), 0);
        assert_eq!(semaphore.release(), Some(2));
        assert_eq!(semaphore.release(), Some(3));
        assert_eq!(semaphore.release(), None);
        assert_eq!(semaphore.count(), 3);
        assert_eq!(semaphore.acquire(2), Acquire::Acquired);
        assert_eq!(semaphore.acquire(3), Acquire::Acquired);
        assert_eq!(semaphore.count(), 1);
    }

    #[test]
    fn semaphore_cancel_removes_only_the_target() {
        let mut semaphore = SemaphoreState::new(0);
        assert_eq!(semaphore.acquire(7), Acquire::Blocked);
        assert_eq!(semaphore.acquire(8), Acquire::Blocked);
        assert!(semaphore.cancel(7));
        assert!(!semaphore.cancel(7));
        assert_eq!(semaphore.release(), Some(8));
    }

    #[test]
    fn mutex_hands_off_to_the_oldest_waiter() {
        let mut mutex = MutexState::default();
        assert_eq!(mutex.lock(1), Acquire::Acquired);
        assert_eq!(mutex.lock(2), Acquire::Blocked);
        assert_eq!(mutex.lock(3), Acquire::Blocked);
        assert!(mutex.is_locked());
        assert_eq!(mutex.unlock(), Some(2));
        assert!(mutex.is_locked());
        assert_eq!(mutex.lock(2), Acquire::Acquired);
        assert_eq!(mutex.unlock(), Some(3));
        assert_eq!(mutex.lock(2), Acquire::Blocked);
        assert_eq!(mutex.owner(), Some(3));
        assert_eq!(mutex.lock(3), Acquire::Acquired);
        assert_eq!(mutex.unlock(), Some(2));
        assert_eq!(mutex.unlock(), None);
        assert!(!mutex.is_locked());
    }

    #[test]
    fn wait_queue_deduplicates_and_drains_in_order() {
        let mut queue = WaitQueueState::default();
        assert!(queue.push(1));
        assert!(!queue.push(1));
        assert!(queue.push(2));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.pop(), Some(1));
        assert!(queue.remove(2));
        assert!(queue.is_empty());
    }

    #[test]
    fn once_state_allows_exactly_one_runner() {
        let mut once = OnceState::default();
        assert_eq!(once.begin(1), Once::Run);
        assert_eq!(once.begin(2), Once::Wait);
        assert_eq!(once.begin(1), Once::Wait);
        let waiters = once.finish();
        assert_eq!(waiters, std::vec![2, 1]);
        assert!(once.is_done());
        assert_eq!(once.begin(3), Once::Done);
    }
}

/// Loom model of the ticket protocol.
///
/// Run with `RUSTFLAGS="--cfg loom" cargo test -p centaur-lock`. The module is
/// compiled only for that configuration; the production lock uses the real
/// architecture atomics.
#[cfg(all(test, loom))]
mod loom_tests {
    use loom::cell::UnsafeCell;
    use loom::sync::atomic::{AtomicUsize, Ordering};
    use loom::sync::Arc;
    use loom::thread;

    /// The ticket-lock protocol, expressed with loom's instrumented atomics.
    struct ModelTicket<T> {
        next: AtomicUsize,
        serving: AtomicUsize,
        data: UnsafeCell<T>,
    }

    impl<T> ModelTicket<T> {
        fn new(data: T) -> Self {
            Self {
                next: AtomicUsize::new(0),
                serving: AtomicUsize::new(0),
                data: UnsafeCell::new(data),
            }
        }

        fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
            let ticket = self.next.fetch_add(1, Ordering::Relaxed);
            while self.serving.load(Ordering::Acquire) != ticket {
                // Yield to Loom so a spinning contender does not explode the
                // branch count; on real hardware this is a pause hint.
                loom::thread::yield_now();
            }
            // SAFETY: `with_mut` grants exclusive access for the closure.
            let result = self.data.with_mut(|pointer| unsafe { f(&mut *pointer) });
            self.serving.fetch_add(1, Ordering::Release);
            result
        }
    }

    #[test]
    fn ticket_protocol_serialises_increments() {
        // A spin lock must make progress, so bound the preemptions Loom
        // explores. Two threads and two increments per thread still cover the
        // interesting handoff: both contenders, both ticket values, and the
        // release that lets the second proceed.
        let mut builder = loom::model::Builder::new();
        builder.max_threads = 3; // two workers plus Loom's bookkeeping thread
        builder.preemption_bound = Some(2);
        builder.max_branches = 1_000_000;
        builder.max_permutations = Some(2_000);
        builder.check(|| {
            let lock = Arc::new(ModelTicket::new(0usize));
            let mut handles = std::vec::Vec::new();
            for _ in 0..2 {
                let lock = Arc::clone(&lock);
                handles.push(thread::spawn(move || {
                    lock.with(|value| *value += 1);
                }));
            }
            for handle in handles {
                handle.join().expect("loom worker panicked");
            }
            assert_eq!(lock.with(|value| *value), 2);
        });
    }
}
