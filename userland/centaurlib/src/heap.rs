//! The userland heap: size classes over pages mapped from VMOs.
//!
//! The allocator itself lives in [`centaur_alloc`]; this module supplies its
//! page source. Each [`PageSource::acquire`] call creates a VMO of the right
//! size, maps it at the next address in a fixed arena, and drops the handle.
//! Pages are never unmapped in v1 (the size-class free lists recycle slots, so
//! steady-state allocation does not grow the arena).

use core::ptr::NonNull;

use centaur_abi::{VMO_PROT_READ, VMO_PROT_WRITE};
use centaur_alloc::{Heap, PageSource};

use crate::sys;

/// First virtual address handed out to the heap.
pub const HEAP_BASE: u64 = 0x4000_0000;
/// Number of pages in the heap arena (64 MiB).
pub const HEAP_PAGES: u64 = 16 * 1024;
/// Bytes per page.
const PAGE: u64 = 4096;

/// Pages acquired directly with `vmo_create` + `vmo_map`.
pub struct VmoPages {
    next: u64,
}

impl PageSource for VmoPages {
    fn acquire(&mut self, pages: usize) -> Option<NonNull<u8>> {
        let count = u64::try_from(pages).ok()?;
        if self.next.checked_add(count)? > HEAP_PAGES {
            return None;
        }
        let address = HEAP_BASE.checked_add(self.next.checked_mul(PAGE)?)?;
        let size = count.checked_mul(PAGE)?;
        let handle = sys::vmo_create(size, 0);
        if handle < 0 {
            return None;
        }
        let handle = handle as u64;
        let mapped = sys::vmo_map(handle, address, 0, size, VMO_PROT_READ | VMO_PROT_WRITE);
        // The mapping outlives the handle; dropping it keeps the handle table
        // small. Pages stay mapped until the address space dies.
        let _ = sys::cap_drop(handle);
        if mapped < 0 {
            return None;
        }
        self.next = self.next.checked_add(count)?;
        // SAFETY: `vmo_map` just mapped `size` writable bytes at `address`,
        // which is page aligned and inside the user address space.
        NonNull::new(address as *mut u8)
    }
}

/// The process-wide allocator.
#[global_allocator]
pub static ALLOCATOR: Heap<VmoPages> = Heap::new(VmoPages { next: 0 });

/// Bytes currently handed out by the allocator.
pub fn allocated_bytes() -> usize {
    ALLOCATOR.allocated_bytes()
}

/// Pages the heap has mapped.
pub fn mapped_pages() -> usize {
    ALLOCATOR.mapped_pages()
}
