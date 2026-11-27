//! Virtual memory objects (VMOs): a contiguous range of memory owned by the
//! kernel and mapped into address spaces through capability handles.
//!
//! `MG 5.4` introduced the type so it can be held in a [`KernelObject`]. For
//! `MG 5.5` a VMO holds the bytes of a child executable; [`crate::process`]
//! loads them when [`proc_spawn`](crate::syscall) is invoked.

use alloc::vec::Vec;

/// A virtual memory object.
pub struct Vmo {
    data: Vec<u8>,
}

// SAFETY: a `Vmo` owns only its `Vec`; it is mutated under the owning process's
// lock or during single-threaded construction.
unsafe impl Send for Vmo {}
// SAFETY: see the `Send` impl above; mutation is serialised by the owner's lock.
unsafe impl Sync for Vmo {}

impl Vmo {
    /// Create a VMO holding `data` (an ELF image, for `proc_spawn`).
    pub fn new(data: Vec<u8>) -> Self {
        Self { data }
    }

    /// The object's contents.
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }
}
