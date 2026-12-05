//! Per-device MMIO mappings and 32/64-bit register accessors.
//!
//! Every device window is mapped on its own through [`ioremap`]. The mapping
//! lives in a virtual range with one unmapped guard page before and after the
//! device pages, so a driver that walks off the end of a BAR faults instead of
//! corrupting a neighbouring device. There is no fixed physical alias of the
//! APIC/HPET hole any more: the local APIC, every I/O APIC, the HPET, while
//! each ECAM bus, each virtio capability region, each NVMe register window, and
//! each MSI-X table gets its own mapping.
//!
//! [`IoMapping`] owns the mapping. Dropping it unmaps the pages and returns the
//! virtual range to the allocator, which is what a driver detach does.
//!
//! The virtual-address allocator is allocation-free (see `centaur-mmio`) so this
//! module works before the kernel heap exists: the local APIC is mapped during
//! early boot.

use core::sync::atomic::{fence, Ordering};

use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_mm::paging::Permissions;
use centaur_mm::{PhysAddr, VirtAddr, PAGE_SIZE};
use centaur_mmio::{AllocError, Allocation, IoSpace};

use crate::mm::paging::{IO_BASE, IO_SIZE};

/// Unmapped pages placed on each side of every mapping.
pub const GUARD_PAGES: u64 = 1;
/// Free-range table slots. Kinds of device window, not devices: bridge BARs
/// are mapped by their driver and the ECAM mappings coalesce on release.
const HOLE_SLOTS: usize = 64;

/// Free virtual ranges inside the MMIO window.
static SPACE: IrqSpinLock<Option<IoSpace<HOLE_SLOTS>>> = IrqSpinLock::new(None);

/// Memory type requested for a device mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheType {
    /// Strongly ordered, uncached: ordinary device registers.
    Uncached,
    /// Write-combining: prefetchable BARs and framebuffer-like windows.
    ///
    /// R8.1 only maps uncached windows; the variant exists so the R8.3/R8.4
    /// block and USB drivers can request the policy without reworking the API.
    #[allow(dead_code)]
    WriteCombining,
}

impl CacheType {
    const fn permissions(self) -> Permissions {
        match self {
            CacheType::Uncached => Permissions::device(),
            CacheType::WriteCombining => Permissions::device_write_combining(),
        }
    }
}

/// An owned virtual mapping of a physical device range.
///
/// The value is not `Clone`: two owners would unmap the same pages twice.
#[derive(Debug)]
pub struct IoMapping {
    /// Address corresponding to the requested physical address.
    virtual_address: u64,
    /// The reserved span, including its guard pages.
    allocation: Allocation,
    /// Requested memory type, kept for diagnostics.
    cache: CacheType,
}

impl IoMapping {
    /// Virtual address that corresponds to the requested physical address.
    ///
    /// The value is page-offset adjusted: `ioremap(phys + 4, ..)` returns the
    /// address of `phys + 4`, not of the containing page.
    pub const fn base(&self) -> u64 {
        self.virtual_address
    }

    /// Number of mapped bytes, rounded up to whole pages.
    pub const fn mapped_bytes(&self) -> u64 {
        self.allocation.map_bytes()
    }

    /// Requested memory type.
    pub const fn cache(&self) -> CacheType {
        self.cache
    }
}

impl Drop for IoMapping {
    fn drop(&mut self) {
        let unmapped = match VirtAddr::try_new(self.allocation.map_base) {
            Some(base) => {
                crate::mm::paging::unmap_device_pages(base, self.allocation.pages as usize).is_ok()
            }
            None => false,
        };
        if !unmapped {
            // Never return a range whose pages might still be mapped: the next
            // device could alias this one.
            warn!(
                target: "mmio",
                "cannot unmap {:#x}+{:#x}; leaking the virtual range",
                self.allocation.map_base,
                self.allocation.map_bytes(),
            );
            return;
        }
        if !release(self.allocation) {
            warn!(
                target: "mmio",
                "cannot return the virtual span at {:#x} to the allocator",
                self.allocation.span_base,
            );
        }
    }
}

/// Map `length` bytes at physical address `physical` with the requested cache
/// type, returning an owned mapping with guard pages.
///
/// `physical` need not be page aligned. The mapping covers the containing
/// pages; [`IoMapping::base`] returns the address of the exact byte requested.
/// Returns `None` for a zero length, an address outside the 52-bit physical
/// range, an exhausted virtual window, or a page-table failure.
pub fn ioremap(physical: u64, length: u64, cache: CacheType) -> Option<IoMapping> {
    if length == 0 {
        return None;
    }
    let page = physical & !(PAGE_SIZE - 1);
    let offset = physical.checked_sub(page)?;
    let bytes = offset.checked_add(length)?;
    PhysAddr::try_new(page)?;

    let allocation = allocate(bytes).ok()?;
    let Some(virtual_base) = VirtAddr::try_new(allocation.map_base) else {
        let _ = release(allocation);
        return None;
    };
    let result = crate::mm::paging::map_range(
        virtual_base,
        PhysAddr::new(page),
        allocation.pages as usize,
        cache.permissions(),
    );
    if result.is_err() {
        let _ = release(allocation);
        return None;
    }
    let mapping = IoMapping {
        virtual_address: allocation.map_base + offset,
        allocation,
        cache,
    };
    info!(
        target: "mmio",
        "mapped {:#x}+{:#x} at {:#x} ({:?}, {} page(s), {} guard page(s) each side)",
        page,
        mapping.mapped_bytes(),
        allocation.map_base,
        mapping.cache(),
        allocation.pages,
        GUARD_PAGES,
    );
    Some(mapping)
}

/// Convenience wrapper for one uncached device register page.
#[allow(dead_code)] // used by platform code that has no BAR to size the window
pub fn ioremap_page(physical: u64) -> Option<IoMapping> {
    ioremap(physical, PAGE_SIZE, CacheType::Uncached)
}

/// Boot self-test for the mapping path and its guard pages.
///
/// Maps a real RAM frame uncached (so the physical page is known good), checks
/// that the bytes round-trip, checks that neither guard page has a translation,
/// drops the mapping, and checks that the virtual range is handed out again.
/// The frame is returned to the allocator afterwards; the device unmap path
/// deliberately does not free it.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let Some(frame) = crate::mm::frame::alloc_frame() else {
        return false;
    };
    let physical = frame.get();
    let Some(first) = ioremap(physical, PAGE_SIZE, CacheType::Uncached) else {
        let _ = crate::mm::frame::free_frame(frame);
        return false;
    };
    let base = first.base();
    write32(base, 0xDEAD_BEEF);
    let round_trip = read32(base) == 0xDEAD_BEEF;

    let span_start = VirtAddr::new_unchecked(first.allocation.span_base);
    let span_end = VirtAddr::new_unchecked(
        first.allocation.span_base + first.allocation.span_bytes() - PAGE_SIZE,
    );
    let guards_absent = crate::mm::paging::translate(span_start).is_none()
        && crate::mm::paging::translate(span_end).is_none();
    drop(first);

    let reused = ioremap(physical, PAGE_SIZE, CacheType::Uncached)
        .is_some_and(|second| second.base() == base);
    let _ = crate::mm::frame::free_frame(frame);
    round_trip && guards_absent && reused
}

fn allocate(bytes: u64) -> Result<Allocation, AllocError> {
    let mut guard = SPACE.lock();
    if guard.is_none() {
        *guard = IoSpace::new(IO_BASE, IO_BASE + IO_SIZE).ok();
    }
    let Some(space) = guard.as_mut() else {
        return Err(AllocError::InvalidRange);
    };
    space.allocate(bytes, GUARD_PAGES)
}

fn release(allocation: Allocation) -> bool {
    let mut guard = SPACE.lock();
    guard
        .as_mut()
        .is_some_and(|space| space.release(allocation))
}

/// Release fence for device register writes.
pub fn write_fence() {
    fence(Ordering::Release);
}

/// Acquire fence for device register reads.
pub fn read_fence() {
    fence(Ordering::Acquire);
}

/// Read one byte from an uncached mapping.
pub fn read8(virtual_address: u64) -> u8 {
    // SAFETY: callers pass an address returned by `ioremap`, which maps at
    // least this byte as device memory.
    unsafe { core::ptr::read_volatile(virtual_address as *const u8) }
}

/// Read a 16-bit register from an uncached mapping.
pub fn read16(virtual_address: u64) -> u16 {
    // SAFETY: as in `read8`; the mapping covers the two bytes.
    unsafe { core::ptr::read_volatile(virtual_address as *const u16) }
}

/// Read a 32-bit register from an uncached mapping.
pub fn read32(virtual_address: u64) -> u32 {
    // SAFETY: as in `read8`; the mapping covers the four bytes.
    unsafe { core::ptr::read_volatile(virtual_address as *const u32) }
}

/// Read a 64-bit register from an uncached mapping.
pub fn read64(virtual_address: u64) -> u64 {
    // SAFETY: as in `read8`; the mapping covers the eight bytes.
    unsafe { core::ptr::read_volatile(virtual_address as *const u64) }
}

/// Write one byte to an uncached mapping.
pub fn write8(virtual_address: u64, value: u8) {
    // SAFETY: callers pass an address returned by `ioremap`, which maps at
    // least this byte as device memory.
    unsafe { core::ptr::write_volatile(virtual_address as *mut u8, value) }
}

/// Write a 16-bit register to an uncached mapping.
pub fn write16(virtual_address: u64, value: u16) {
    // SAFETY: as in `write8`; the mapping covers the two bytes.
    unsafe { core::ptr::write_volatile(virtual_address as *mut u16, value) }
}

/// Write a 32-bit register to an uncached mapping.
pub fn write32(virtual_address: u64, value: u32) {
    // SAFETY: as in `write8`; the mapping covers the four bytes.
    unsafe { core::ptr::write_volatile(virtual_address as *mut u32, value) }
}

/// Write a 64-bit register to an uncached mapping.
pub fn write64(virtual_address: u64, value: u64) {
    // SAFETY: as in `write8`; the mapping covers the eight bytes.
    unsafe { core::ptr::write_volatile(virtual_address as *mut u64, value) }
}
