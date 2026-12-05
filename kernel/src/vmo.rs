//! Virtual memory objects (VMOs): page-aligned memory owned by the kernel and
//! mapped into address spaces through capability handles.
//!
//! A VMO created by [`Vmo::create`] owns a physically contiguous range of
//! zeroed frames. The frames are mapped into user space with
//! [`AddressSpace::map_phys`](crate::mm::address_space::AddressSpace::map_phys),
//! so two processes that map the same VMO share the same physical pages and see
//! each other's writes.
//!
//! [`Vmo::new`] keeps a byte vector for the ELF images used by `proc_spawn`;
//! such a VMO is read-only from userland and cannot be mapped.

use alloc::vec::Vec;

use centaur_mm::{PhysAddr, PAGE_SIZE};

use crate::mm::frame;

/// Largest VMO a process may create, in bytes.
///
/// The backing frames are contiguous, so the bound keeps a single allocation
/// from fragmenting physical memory. Sixteen MiB is enough for a shared ring and
/// a large mailbox while still failing cleanly on a small machine.
pub const MAX_VMO_BYTES: u64 = 16 * 1024 * 1024;

/// Where a VMO's bytes live.
// The byte variant is only built by process self-tests today; keep the dead-code
// lint quiet in product builds without pretending it is reachable there.
#[cfg_attr(not(feature = "selftest"), allow(dead_code))]
enum Backing {
    /// A kernel-owned byte vector (an ELF image).
    Bytes(Vec<u8>),
    /// A contiguous run of zeroed physical frames.
    Frames { base: PhysAddr, pages: usize },
}

/// A virtual memory object.
pub struct Vmo {
    backing: Backing,
}

// SAFETY: the frame variant owns its frames exclusively and only accesses them
// through the direct map; the byte variant owns its `Vec`. Handles share a VMO
// through `Arc`, and mutation is serialised by the owning process's address
// space and the kernel's single-CPU syscall path.
unsafe impl Send for Vmo {}
// SAFETY: see the `Send` impl above.
unsafe impl Sync for Vmo {}

impl Vmo {
    /// Create a VMO from an existing byte buffer (used for executable images).
    #[cfg_attr(not(feature = "selftest"), allow(dead_code))] // built by process self-tests
    pub fn new(data: Vec<u8>) -> Self {
        Self {
            backing: Backing::Bytes(data),
        }
    }

    /// Create a zeroed VMO of `size` bytes, rounding up to a page.
    ///
    /// Returns `None` for a zero, oversized, or unallocatable request.
    pub fn create(size: u64) -> Option<Self> {
        if size == 0 || size > MAX_VMO_BYTES {
            return None;
        }
        let pages = size.div_ceil(PAGE_SIZE);
        let pages_usize = usize::try_from(pages).ok()?;
        let base = frame::alloc_contiguous(pages_usize, PAGE_SIZE, false)?;
        Some(Self {
            backing: Backing::Frames {
                base,
                pages: pages_usize,
            },
        })
    }

    /// The object's length in bytes.
    pub fn size(&self) -> u64 {
        match &self.backing {
            Backing::Bytes(data) => data.len() as u64,
            Backing::Frames { pages, .. } => *pages as u64 * PAGE_SIZE,
        }
    }

    /// Copy the whole object into a fresh byte vector.
    ///
    /// Used by `proc_spawn`, which needs a contiguous executable image even when
    /// userland built the VMO page by page.
    pub fn read_all(&self) -> Vec<u8> {
        match &self.backing {
            Backing::Bytes(data) => data.clone(),
            Backing::Frames { .. } => {
                let mut out = alloc::vec![0u8; self.size() as usize];
                if self.read_at(0, &mut out).is_err() {
                    out.clear();
                }
                out
            }
        }
    }

    /// Copy `out.len()` bytes starting at `offset` into `out`.
    pub fn read_at(&self, offset: u64, out: &mut [u8]) -> Result<(), ()> {
        let end = offset.checked_add(out.len() as u64).ok_or(())?;
        if end > self.size() {
            return Err(());
        }
        match &self.backing {
            Backing::Bytes(data) => {
                let start = offset as usize;
                out.copy_from_slice(&data[start..start + out.len()]);
            }
            Backing::Frames { base, .. } => {
                let physical = base.checked_add(offset).ok_or(())?;
                let virtual_address = frame::phys_to_virt(physical).ok_or(())?;
                // SAFETY: `physical` is inside a frame range owned by this VMO,
                // the direct map is linear and covers the whole range, and `out`
                // is a distinct kernel slice. The bounds check above guarantees
                // the read stays inside the VMO.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        virtual_address.get() as *const u8,
                        out.as_mut_ptr(),
                        out.len(),
                    );
                }
            }
        }
        Ok(())
    }

    /// Copy `data` into the VMO starting at `offset`.
    pub fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), ()> {
        let end = offset.checked_add(data.len() as u64).ok_or(())?;
        if end > self.size() {
            return Err(());
        }
        match &self.backing {
            Backing::Bytes(_) => return Err(()),
            Backing::Frames { base, .. } => {
                let physical = base.checked_add(offset).ok_or(())?;
                let virtual_address = frame::phys_to_virt(physical).ok_or(())?;
                // SAFETY: as in `read_at`; the write stays inside this VMO's
                // exclusively owned frames.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        virtual_address.get() as *mut u8,
                        data.len(),
                    );
                }
            }
        }
        Ok(())
    }

    /// The physical base of a frame-backed VMO.
    pub fn physical_base(&self) -> Option<PhysAddr> {
        match &self.backing {
            Backing::Bytes(_) => None,
            Backing::Frames { base, .. } => Some(*base),
        }
    }
}

impl Drop for Vmo {
    fn drop(&mut self) {
        if let Backing::Frames { base, pages } = &self.backing {
            for page in 0..*pages {
                let offset = page as u64 * PAGE_SIZE;
                if let Some(frame) = base.checked_add(offset) {
                    let _ = frame::free_frame(frame);
                }
            }
        }
    }
}
