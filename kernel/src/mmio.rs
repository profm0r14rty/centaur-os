//! Uncached device MMIO mappings.
//!
//! The APIC, I/O APIC, and HPET live in the standard 4 MiB hole at
//! `0xFEC0_0000`. [`crate::mm::paging`] maps that window once at
//! [`DEVICE_BASE`] with the `UC` memory type, so [`phys_to_virt`] is a checked
//! subtraction for the common case.
//!
//! Firmware may describe a device outside that window. Such a page is mapped on
//! demand in the same virtual area with the same `UC` policy. This replaces the
//! Phase 2 hack that scanned Limine's live PML4 for an unused slot.

use core::sync::atomic::{AtomicU64, Ordering};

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
    map_on_demand(physical)
}

fn map_on_demand(physical: u64) -> Option<u64> {
    let page = physical & !(PAGE_SIZE - 1);
    let offset = physical - page;
    let virtual_address = NEXT.fetch_add(PAGE_SIZE, Ordering::AcqRel);
    crate::mm::paging::map(
        VirtAddr::try_new(virtual_address)?,
        PhysAddr::try_new(page)?,
        Permissions::device(),
    )
    .ok()?;
    info!(
        target: "mmio",
        "mapped device page {:#x} at {:#x} (UC)",
        page,
        virtual_address,
    );
    Some(virtual_address + offset)
}
