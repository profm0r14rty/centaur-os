//! Host-testable memory-management core for the Chiron kernel.
//!
//! This crate owns the parts of memory management that can be reasoned about
//! without privileged instructions:
//!
//! * [`addr`] — validated physical and virtual address newtypes plus the HHDM
//!   translation helper.
//! * [`bitmap`] — the physical frame allocator with double-free and
//!   invalid-free detection.
//!
//! Page-table walking, slab allocation, and virtual memory areas will join
//! these modules as Phase 3 progresses. The kernel is thin glue: allocate
//! frames, fill page-table pages through the direct map, and issue `invlpg`.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]

#[cfg(test)]
#[path = "../../test-config.rs"]
mod test_config;

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod addr;
pub mod bitmap;
pub mod heap;
pub mod paging;
pub mod vma;

pub use addr::{Hhdm, PhysAddr, VirtAddr, PAGE_SHIFT, PAGE_SIZE, USER_SPACE_END};
pub use bitmap::{AllocError, BitmapAllocator, FreeError, InitError, MemoryRegion, Stats};
pub use heap::{Heap, HeapBackend, HeapStats};
pub use paging::{
    CachePolicy, Entry, FrameAccess, MapError, MapSize, PageTable, Permissions, Translation,
    Unmapped,
};
pub use vma::{Space, VmError, Vma, VmaKind, VmaTree};
