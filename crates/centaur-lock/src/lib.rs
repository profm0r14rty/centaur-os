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

#[cfg(test)]
extern crate std;

use core::cell::UnsafeCell;
use core::fmt;
use core::hint;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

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
                for _ in 0..10_000 {
                    *lock.lock() += 1;
                }
            }));
        }
        for handle in handles {
            handle.join().expect("worker thread panicked");
        }
        assert_eq!(*lock.lock(), 40_000);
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
