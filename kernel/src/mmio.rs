//! A small, fixed MMIO window.
//!
//! Limine's higher-half direct map covers RAM but not the PCI/APIC/HPET MMIO
//! holes. Phase 2 needs three byte ranges below 4 GiB: the I/O APIC
//! (`0xFEC0_0000`), the local APIC (`0xFEE0_0000`), and the HPET
//! (`0xFED0_0000`). Rather than duplicate Phase 3's page-table ownership, this
//! module adds one 1 GiB identity window at physical `0xC000_0000` using 2 MiB
//! pages marked present, writable, and cache-disabled.
//!
//! The window lives at an otherwise-unused PML4 slot; the slot is discovered by
//! scanning the current top-level table. A full page-table rewrite, guard
//! pages, and uncached device mappings remain Phase 3 work.

use core::sync::atomic::{AtomicU64, Ordering};

use centaur_log::{info, warn};

use crate::cpu;
use crate::sync::SyncUnsafeCell;

/// Physical base of the mapped window (1 GiB aligned).
pub const PHYS_BASE: u64 = 0xC000_0000;
/// Size of the mapped window (1 GiB).
pub const SIZE: u64 = 0x4000_0000;
/// 2 MiB page size.
const PAGE_2M: u64 = 0x20_0000;
/// Page-table entry flags: present | writable | page-size | cache-disable.
const ENTRY_FLAGS: u64 = 0x1 | 0x2 | 0x80 | 0x10;
/// `CR0.WP`.
const CR0_WP: u64 = 1 << 16;

/// A page-table page. The bytes are only accessed through the address of the
/// page, never through this field.
#[allow(dead_code)] // the page is used as raw 4096-byte storage
#[repr(align(4096))]
struct Page([u8; 4096]);

/// The new PDPT (only entry 0 is used because the window is 1 GiB aligned).
static PDPT: SyncUnsafeCell<Page> = SyncUnsafeCell::new(Page([0; 4096]));
/// The new PD (one 2 MiB entry per 2 MiB of the window).
static PD: SyncUnsafeCell<Page> = SyncUnsafeCell::new(Page([0; 4096]));

/// Virtual base of the window, or zero before [`init`].
static WINDOW: AtomicU64 = AtomicU64::new(0);

/// Install the MMIO window. Returns `false` if no free PML4 slot exists or the
/// kernel's physical base is unknown.
pub fn init(hhdm: u64, executable_physical: u64, executable_virtual: u64) -> bool {
    if WINDOW.load(Ordering::Acquire) != 0 {
        return true;
    }
    if executable_physical == 0 || executable_virtual == 0 || hhdm == 0 {
        warn!(target: "mmio", "cannot map MMIO without HHDM and executable bases");
        return false;
    }

    let cr3 = cpu::read_cr3() & !0xFFF;
    let Some(pml4_virtual) = hhdm.checked_add(cr3) else {
        warn!(target: "mmio", "CR3 is outside the direct map");
        return false;
    };
    let pml4 = pml4_virtual as *mut u64;

    // Find an unused top-level slot. Entries 0..255 hold user/low mappings and
    // 256..511 hold the HHDM and kernel image; the scan simply skips whatever
    // is already present.
    let mut slot = None;
    for index in 256..511u64 {
        // SAFETY: `pml4` points at the live PML4 through the HHDM; `index` is a
        // valid entry index.
        if unsafe { core::ptr::read_volatile(pml4.add(index as usize)) } & 1 == 0 {
            slot = Some(index);
            break;
        }
    }
    let Some(pml4_index) = slot else {
        warn!(target: "mmio", "no free PML4 slot for the MMIO window");
        return false;
    };

    let pdpt_physical = physical_of(PDPT.get() as u64, executable_physical, executable_virtual);
    let pd_physical = physical_of(PD.get() as u64, executable_physical, executable_virtual);
    let (Some(pdpt_physical), Some(pd_physical)) = (pdpt_physical, pd_physical) else {
        warn!(target: "mmio", "page-table physical address overflow");
        return false;
    };

    let virtual_base = (0xFFFFu64 << 48) | (pml4_index << 39);
    let pdpt = PDPT.get().cast::<u64>();
    let pd = PD.get().cast::<u64>();

    // CR0.WP would fault if the bootloader left the paging structures read-only.
    let cr0 = cpu::read_cr0();
    cpu::write_cr0(cr0 & !CR0_WP);

    // SAFETY: the page-table pages are static, 4 KiB aligned, and exclusively
    // owned by this boot-time routine. The PML4 is reachable through the HHDM,
    // and the slot was verified to be absent above.
    unsafe {
        core::ptr::write_bytes(pdpt.cast::<u8>(), 0, 4096);
        core::ptr::write_bytes(pd.cast::<u8>(), 0, 4096);
        for index in 0..(SIZE / PAGE_2M) {
            let entry = (PHYS_BASE + index * PAGE_2M) | ENTRY_FLAGS;
            core::ptr::write_volatile(pd.add(index as usize), entry);
        }
        core::ptr::write_volatile(pdpt, pd_physical | 0x3);
        core::ptr::write_volatile(pml4.add(pml4_index as usize), pdpt_physical | 0x3);
    }

    cpu::write_cr0(cr0);
    // Flush stale TLB entries for the new window.
    cpu::write_cr3(cpu::read_cr3());

    WINDOW.store(virtual_base, Ordering::Release);
    info!(
        target: "mmio",
        "mapped physical {:#x}-{:#x} at {:#x} (PML4 slot {}, 2 MiB pages)",
        PHYS_BASE,
        PHYS_BASE + SIZE,
        virtual_base,
        pml4_index
    );
    true
}

/// Translate a physical MMIO address inside [`PHYS_BASE`]..[`PHYS_BASE+SIZE`].
pub fn phys_to_virt(physical: u64) -> Option<u64> {
    let window = WINDOW.load(Ordering::Acquire);
    if window == 0 || !(PHYS_BASE..PHYS_BASE + SIZE).contains(&physical) {
        return None;
    }
    window.checked_add(physical - PHYS_BASE)
}

/// Convert a kernel-image virtual address into its physical address.
fn physical_of(virtual_address: u64, physical_base: u64, virtual_base: u64) -> Option<u64> {
    let offset = virtual_address.checked_sub(virtual_base)?;
    physical_base.checked_add(offset)
}
