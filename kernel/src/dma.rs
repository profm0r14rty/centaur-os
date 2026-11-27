//! Physically contiguous DMA buffers.
//!
//! Devices program physical addresses into descriptors, while the CPU reaches
//! the same memory through the higher-half direct map. [`DmaBuffer`] owns a
//! contiguous, zeroed allocation and exposes both views. It is freed on drop;
//! a buffer must not outlive the device operation that references it.

use centaur_mm::PAGE_SIZE;

use crate::mm::frame;

/// A physically contiguous, zeroed DMA allocation.
pub struct DmaBuffer {
    physical: u64,
    pages: usize,
    virtual_address: u64,
}

impl DmaBuffer {
    /// Allocate at least `bytes` of physically contiguous, zeroed memory.
    pub fn alloc(bytes: usize) -> Option<Self> {
        if bytes == 0 {
            return None;
        }
        let pages = bytes.div_ceil(PAGE_SIZE as usize);
        let physical = frame::alloc_contiguous(pages, PAGE_SIZE, false)?;
        let virtual_address = frame::phys_to_virt(physical)?.get();
        Some(Self {
            physical: physical.get(),
            pages,
            virtual_address,
        })
    }

    /// The physical address programmed into a descriptor.
    pub const fn physical(&self) -> u64 {
        self.physical
    }

    /// The CPU virtual address of the first byte.
    pub const fn virtual_address(&self) -> u64 {
        self.virtual_address
    }

    /// The allocation size in bytes.
    pub const fn len(&self) -> u64 {
        self.pages as u64 * PAGE_SIZE
    }

    /// Read the buffer as a byte slice.
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: the allocation covers `pages * PAGE_SIZE` bytes, mapped RW
        // through the direct map, and lives for as long as `self`.
        unsafe {
            core::slice::from_raw_parts(self.virtual_address as *const u8, self.len() as usize)
        }
    }

    /// Read the buffer as a mutable byte slice.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: as in `as_slice`; `&mut self` proves exclusive access.
        unsafe {
            core::slice::from_raw_parts_mut(self.virtual_address as *mut u8, self.len() as usize)
        }
    }

    /// Write bytes at `offset`, returning `false` when they do not fit.
    pub fn write_at(&mut self, offset: usize, bytes: &[u8]) -> bool {
        let Some(end) = offset.checked_add(bytes.len()) else {
            return false;
        };
        if end > self.len() as usize {
            return false;
        }
        self.as_mut_slice()[offset..end].copy_from_slice(bytes);
        true
    }

    /// Read bytes at `offset`.
    pub fn read_at(&self, offset: usize, out: &mut [u8]) -> bool {
        let Some(end) = offset.checked_add(out.len()) else {
            return false;
        };
        if end > self.len() as usize {
            return false;
        }
        out.copy_from_slice(&self.as_slice()[offset..end]);
        true
    }

    /// Read one byte.
    pub fn read_u8(&self, offset: usize) -> Option<u8> {
        self.as_slice().get(offset).copied()
    }

    /// Write one byte.
    pub fn write_u8(&mut self, offset: usize, value: u8) -> bool {
        match self.as_mut_slice().get_mut(offset) {
            Some(slot) => {
                *slot = value;
                true
            }
            None => false,
        }
    }
}

impl Drop for DmaBuffer {
    fn drop(&mut self) {
        for page in 0..self.pages {
            let physical = self.physical + page as u64 * PAGE_SIZE;
            let _ = frame::free_frame(centaur_mm::PhysAddr::new(physical));
        }
    }
}
