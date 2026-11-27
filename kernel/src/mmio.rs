//! Uncached device MMIO mappings and 32/64-bit register accessors.
//!
//! The APIC, I/O APIC, and HPET live in the standard 4 MiB hole at
//! `0xFEC0_0000`. [`crate::mm::paging`] maps that window once at
//! [`DEVICE_BASE`] with the `UC` memory type, so [`phys_to_virt`] is a checked
//! subtraction for the common case.
//!
//! Firmware may describe a device outside that window (PCI BARs and ECAM are
//! the usual cases). Such pages are mapped on demand with the same `UC`
//! policy. The accessors below are the only place device memory is read or
//! written; each one documents why the address is a valid mapping.

use core::sync::atomic::{fence, AtomicU64, Ordering};

use centaur_log::info;
use centaur_mm::paging::Permissions;
use centaur_mm::{PhysAddr, VirtAddr, PAGE_SIZE};

use crate::mm::paging::{DEVICE_BASE, DEVICE_PHYSICAL, DEVICE_SIZE};

/// First virtual address used for on-demand device mappings.
static NEXT: AtomicU64 = AtomicU64::new(DEVICE_BASE + DEVICE_SIZE);

/// Translate a physical MMIO address to an uncached virtual mapping.
///
/// Returns `None` when the address is outside the physical address limit, the
/// page tables are not active, or the mapping could not be created.
pub fn phys_to_virt(physical: u64) -> Option<u64> {
    if (DEVICE_PHYSICAL..DEVICE_PHYSICAL + DEVICE_SIZE).contains(&physical) {
        return Some(DEVICE_BASE + (physical - DEVICE_PHYSICAL));
    }
    let page = physical & !(PAGE_SIZE - 1);
    let offset = physical - page;
    Some(map_region(page, PAGE_SIZE)? + offset)
}

/// Map a physical range uncached and return its virtual base.
///
/// The returned address corresponds to `physical`, which need not be page
/// aligned; the mapping starts at the containing page. Every call reserves a
/// fresh virtual range, so a BAR and an ECAM window never alias even if their
/// physical pages overlap.
pub fn map_region(physical: u64, size: u64) -> Option<u64> {
    if size == 0 {
        return None;
    }
    let page = physical & !(PAGE_SIZE - 1);
    let offset = physical - page;
    let bytes = offset.checked_add(size)?;
    let pages = bytes.div_ceil(PAGE_SIZE) as usize;
    let virtual_address = NEXT.fetch_add(pages as u64 * PAGE_SIZE, Ordering::AcqRel);
    crate::mm::paging::map_range(
        VirtAddr::try_new(virtual_address)?,
        PhysAddr::try_new(page)?,
        pages,
        Permissions::device(),
    )
    .ok()?;
    info!(
        target: "mmio",
        "mapped {:#x}+{:#x} at {:#x} (UC, {} pages)",
        page,
        bytes,
        virtual_address,
        pages,
    );
    Some(virtual_address + offset)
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
    // SAFETY: callers pass an address returned by `phys_to_virt`/`map_region`,
    // which maps at least this byte as device memory.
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
    // SAFETY: callers pass an address returned by `phys_to_virt`/`map_region`,
    // which maps at least this byte as device memory.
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
