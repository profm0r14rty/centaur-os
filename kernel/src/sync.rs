//! A minimal `Sync` wrapper around [`core::cell::UnsafeCell`].
//!
//! The kernel has a handful of single-writer structures whose lifetime spans
//! the whole boot: the GDT, TSS, IDT, and the CPU feature record. There is no
//! allocator and no `OnceLock` in `core`, so a static [`UnsafeCell`] is the
//! natural home. This wrapper asserts the discipline at the type level and
//! forces every access through [`SyncUnsafeCell::get`], where the caller must
//! write a `// SAFETY:` comment.

use core::cell::UnsafeCell;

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
