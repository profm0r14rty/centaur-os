//! A minimal `Sync` wrapper around [`core::cell::UnsafeCell`].
//!
//! The kernel has a handful of single-writer structures whose lifetime spans
//! the whole boot: the GDT, TSS, IDT, and the CPU feature record. There is no
//! allocator and no `OnceLock` in `core`, so a static [`UnsafeCell`] is the
//! natural home. This wrapper asserts the discipline at the type level and
//! forces every access through [`SyncUnsafeCell::get`], where the caller must
//! write a `// SAFETY:` comment.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};

#[cfg(feature = "selftest")]
use centaur_lock::SemaphoreState;
use centaur_lock::{
    Acquire, IrqSpinLock, MutexState, Once as OnceAction, OnceState, WaitQueueState,
};

use crate::cpu;
use crate::sched;
use crate::thread;

/// An [`UnsafeCell`] that may be placed in a `static`.
///
/// # Safety
///
/// Implementors must guarantee that no two CPUs mutate the value concurrently.
/// The kernel uses this only for boot-time tables written once before they are
/// loaded into the CPU, and for immutable data afterwards.
pub struct SyncUnsafeCell<T> {
    value: UnsafeCell<T>,
}

// SAFETY: see the type-level contract; the kernel's uses are single-writer.
unsafe impl<T: Send> Sync for SyncUnsafeCell<T> {}

impl<T> SyncUnsafeCell<T> {
    /// Create a new cell containing `value`.
    pub const fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
        }
    }

    /// Return a raw pointer to the contained value.
    pub const fn get(&self) -> *mut T {
        self.value.get()
    }
}

/// A sleeping mutual-exclusion lock.
///
/// Contenders that cannot take the lock queue themselves and block; the
/// unlock path hands the lock directly to the oldest waiter and wakes it. The
/// state machine lives in [`centaur_lock::MutexState`] and is unit-tested on
/// the host.
pub struct Mutex<T> {
    state: IrqSpinLock<MutexState>,
    data: UnsafeCell<T>,
}

// SAFETY: the state lock serialises ownership; `T: Send` allows the protected
// value to move between threads.
unsafe impl<T: Send> Sync for Mutex<T> {}
// SAFETY: `Mutex<T>` owns its value, so sending it is sound when `T` is `Send`.
unsafe impl<T: Send> Send for Mutex<T> {}

impl<T> Mutex<T> {
    /// Create an unlocked mutex containing `value`.
    pub const fn new(value: T) -> Self {
        Self {
            state: IrqSpinLock::new(MutexState::new()),
            data: UnsafeCell::new(value),
        }
    }

    /// Acquire the lock, blocking until it is available.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        let id = thread::current_id();
        loop {
            let flags = cpu::read_flags();
            cpu::disable_interrupts();
            let acquired = {
                let mut state = self.state.lock();
                state.lock(id) == Acquire::Acquired
            };
            if acquired {
                cpu::write_flags(flags);
                return MutexGuard {
                    mutex: self,
                    _not_send: PhantomData,
                };
            }
            // Interrupts stay disabled across the block so a wakeup cannot be
            // lost between queueing and the state change.
            sched::block_current();
            cpu::write_flags(flags);
        }
    }

    /// Whether the mutex is currently held (stress diagnostics).
    #[cfg_attr(not(feature = "qtest-stress"), allow(dead_code))]
    pub fn is_locked(&self) -> bool {
        self.state.lock().is_locked()
    }

    /// The current owner id, if any (stress diagnostics).
    #[cfg_attr(not(feature = "qtest-stress"), allow(dead_code))]
    pub fn owner(&self) -> Option<u64> {
        self.state.lock().owner()
    }

    /// Number of queued waiters (stress diagnostics).
    #[cfg_attr(not(feature = "qtest-stress"), allow(dead_code))]
    pub fn waiters(&self) -> usize {
        self.state.lock().waiters()
    }

    /// Try to acquire the lock without blocking.
    #[cfg(feature = "selftest")]
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        let id = thread::current_id();
        let mut state = self.state.lock();
        if state.lock(id) == Acquire::Acquired {
            drop(state);
            Some(MutexGuard {
                mutex: self,
                _not_send: PhantomData,
            })
        } else {
            state.cancel(id);
            None
        }
    }

    /// Release the lock and wake the oldest waiter.
    fn unlock(&self) {
        let flags = cpu::read_flags();
        cpu::disable_interrupts();
        let waiter = {
            let mut state = self.state.lock();
            state.unlock()
        };
        if let Some(id) = waiter {
            sched::wake(id);
        }
        cpu::write_flags(flags);
    }
}

/// RAII guard for [`Mutex`].
#[must_use = "dropping the guard releases the mutex"]
pub struct MutexGuard<'a, T> {
    mutex: &'a Mutex<T>,
    // Guards must not migrate to another CPU.
    _not_send: PhantomData<*mut ()>,
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: holding the guard proves exclusive access to the value.
        unsafe { &*self.mutex.data.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: holding the guard proves exclusive access to the value.
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        self.mutex.unlock();
    }
}

/// A counting semaphore that blocks instead of spinning.
#[cfg(feature = "selftest")]
pub struct Semaphore {
    state: IrqSpinLock<SemaphoreState>,
}

#[cfg(feature = "selftest")]
impl Semaphore {
    /// Create a semaphore with `count` permits.
    pub const fn new(count: usize) -> Self {
        Self {
            state: IrqSpinLock::new(SemaphoreState::new(count)),
        }
    }

    /// Take one permit, blocking while none is available.
    pub fn wait(&self) {
        let id = thread::current_id();
        loop {
            let flags = cpu::read_flags();
            cpu::disable_interrupts();
            let acquired = {
                let mut state = self.state.lock();
                state.acquire(id) == Acquire::Acquired
            };
            if acquired {
                cpu::write_flags(flags);
                return;
            }
            sched::block_current();
            cpu::write_flags(flags);
        }
    }

    /// Try to take a permit without blocking.
    pub fn try_wait(&self) -> bool {
        let id = thread::current_id();
        let mut state = self.state.lock();
        if state.acquire(id) == Acquire::Acquired {
            true
        } else {
            state.cancel(id);
            false
        }
    }

    /// Return one permit and wake one waiter.
    pub fn signal(&self) {
        let flags = cpu::read_flags();
        cpu::disable_interrupts();
        let waiter = {
            let mut state = self.state.lock();
            state.release()
        };
        if let Some(id) = waiter {
            sched::wake(id);
        }
        cpu::write_flags(flags);
    }

    /// Available permits.
    pub fn count(&self) -> usize {
        self.state.lock().count()
    }
}

/// A FIFO queue of blocked threads.
pub struct WaitQueue {
    state: IrqSpinLock<WaitQueueState>,
}

impl WaitQueue {
    /// Create an empty queue.
    pub const fn new() -> Self {
        Self {
            state: IrqSpinLock::new(WaitQueueState::new()),
        }
    }

    /// Block for at most until `deadline`, returning `true` on timeout.
    pub fn wait_timeout(&self, deadline: u64) -> bool {
        let id = thread::current_id();
        let flags = cpu::read_flags();
        cpu::disable_interrupts();
        let queued = self.state.lock().push(id);
        sched::sleep_until(deadline);
        // A stale timer entry can wake the thread before the deadline; that is
        // not a timeout.
        let timed_out = queued && self.state.lock().remove(id) && sched::now_ticks() >= deadline;
        cpu::write_flags(flags);
        timed_out
    }

    /// Add `id` to the queue without sleeping. Used by multi-object waits that
    /// register on several queues and then block once.
    pub fn register(&self, id: u64) -> bool {
        let flags = cpu::read_flags();
        cpu::disable_interrupts();
        let queued = self.state.lock().push(id);
        cpu::write_flags(flags);
        queued
    }

    /// Remove `id` from the queue after a multi-object wait.
    pub fn unregister(&self, id: u64) {
        let flags = cpu::read_flags();
        cpu::disable_interrupts();
        let _ = self.state.lock().remove(id);
        cpu::write_flags(flags);
    }

    /// Block until `predicate` is true or `deadline` passes.
    ///
    /// The waiter is queued before the predicate is evaluated, so a completion
    /// that lands between the caller's own check and this call either satisfies
    /// the predicate here or wakes the thread afterwards. Returns `true` when the
    /// predicate held, `false` on the deadline.
    pub fn wait_for(&self, deadline: u64, predicate: &dyn Fn() -> bool) -> bool {
        let id = thread::current_id();
        let flags = cpu::read_flags();
        cpu::disable_interrupts();
        loop {
            let queued = self.state.lock().push(id);
            if predicate() {
                if queued {
                    self.state.lock().remove(id);
                }
                cpu::write_flags(flags);
                return true;
            }
            sched::sleep_until(deadline);
            // A thread can be woken by a stale timer entry left behind by an
            // earlier wait (the scheduler does not remove an entry when a wait
            // ends early). Only report a timeout when the deadline really
            // passed; otherwise treat the wakeup as spurious and re-check.
            let timed_out =
                queued && self.state.lock().remove(id) && sched::now_ticks() >= deadline;
            cpu::write_flags(flags);
            if timed_out {
                return predicate();
            }
            // Woken by a completion: loop and re-check.
            cpu::disable_interrupts();
        }
    }

    /// Wake the oldest waiter.
    pub fn wake_one(&self) {
        let flags = cpu::read_flags();
        cpu::disable_interrupts();
        let waiter = {
            let mut state = self.state.lock();
            state.pop()
        };
        if let Some(id) = waiter {
            sched::wake(id);
        }
        cpu::write_flags(flags);
    }

    /// Wake every waiter.
    pub fn wake_all(&self) {
        let flags = cpu::read_flags();
        cpu::disable_interrupts();
        let waiters = {
            let mut state = self.state.lock();
            state.drain()
        };
        for id in waiters {
            sched::wake(id);
        }
        cpu::write_flags(flags);
    }
}

impl Default for WaitQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// A condition variable used with [`Mutex`].
#[cfg(feature = "selftest")]
pub struct Condvar {
    queue: WaitQueue,
}

#[cfg(feature = "selftest")]
impl Condvar {
    /// Create an empty condition variable.
    pub const fn new() -> Self {
        Self {
            queue: WaitQueue::new(),
        }
    }

    /// Atomically release `guard` and block until notified.
    ///
    /// The condvar queue insertion happens before the mutex is released and
    /// with interrupts disabled, so a notifier cannot slip in between the two
    /// operations on a single CPU.
    pub fn wait<'a, T>(&self, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        let mutex = guard.mutex;
        let id = thread::current_id();
        let flags = cpu::read_flags();
        cpu::disable_interrupts();
        self.queue.state.lock().push(id);
        drop(guard);
        sched::block_current();
        cpu::write_flags(flags);
        mutex.lock()
    }

    /// Wake one waiter.
    pub fn notify_one(&self) {
        self.queue.wake_one();
    }

    /// Wake every waiter.
    pub fn notify_all(&self) {
        self.queue.wake_all();
    }
}

#[cfg(feature = "selftest")]
impl Default for Condvar {
    fn default() -> Self {
        Self::new()
    }
}

/// A one-shot initialisation gate.
pub struct Once {
    state: IrqSpinLock<OnceState>,
}

impl Once {
    /// Create an uninitialised gate.
    pub const fn new() -> Self {
        Self {
            state: IrqSpinLock::new(OnceState::new()),
        }
    }

    /// Run `initialiser` exactly once across all threads.
    pub fn call_once(&self, initialiser: impl FnOnce()) {
        let id = thread::current_id();
        loop {
            let flags = cpu::read_flags();
            cpu::disable_interrupts();
            let action = {
                let mut state = self.state.lock();
                state.begin(id)
            };
            match action {
                OnceAction::Run => {
                    cpu::write_flags(flags);
                    initialiser();
                    let flags = cpu::read_flags();
                    cpu::disable_interrupts();
                    let waiters = {
                        let mut state = self.state.lock();
                        state.finish()
                    };
                    for waiter in waiters {
                        sched::wake(waiter);
                    }
                    cpu::write_flags(flags);
                    return;
                }
                OnceAction::Wait => {
                    sched::block_current();
                    cpu::write_flags(flags);
                }
                OnceAction::Done => {
                    cpu::write_flags(flags);
                    return;
                }
            }
        }
    }

    /// Whether the initialiser has completed.
    #[cfg(feature = "selftest")]
    pub fn is_completed(&self) -> bool {
        self.state.lock().is_done()
    }
}

impl Default for Once {
    fn default() -> Self {
        Self::new()
    }
}

/// A lazily initialised value.
pub struct LazyLock<T, F = fn() -> T> {
    once: Once,
    value: UnsafeCell<Option<T>>,
    initialiser: F,
}

// SAFETY: `Once` serialises the single write to `value`; after initialisation
// the value is immutable. `T: Send + Sync` and `F` must be shareable.
unsafe impl<T: Send + Sync, F: Send + Sync> Sync for LazyLock<T, F> {}
// SAFETY: the structure owns both the value and the initialiser.
unsafe impl<T: Send, F: Send> Send for LazyLock<T, F> {}

impl<T, F: Fn() -> T> LazyLock<T, F> {
    /// Create a value that is initialised on first access.
    pub const fn new(initialiser: F) -> Self {
        Self {
            once: Once::new(),
            value: UnsafeCell::new(None),
            initialiser,
        }
    }

    /// Force initialisation and return the value.
    pub fn force(&self) -> &T {
        self.once.call_once(|| {
            // SAFETY: `Once` guarantees this closure runs once, and no reader
            // observes `value` until `call_once` returns.
            unsafe {
                *self.value.get() = Some((self.initialiser)());
            }
        });
        // SAFETY: the initialiser has run, so the option is `Some`. The
        // reference is valid for as long as `self`.
        unsafe {
            (*self.value.get())
                .as_ref()
                .expect("LazyLock initialised before access")
        }
    }
}

impl<T, F: Fn() -> T> Deref for LazyLock<T, F> {
    type Target = T;

    fn deref(&self) -> &T {
        self.force()
    }
}
