//! User address spaces.
//!
//! An [`AddressSpace`] owns a lower-half PML4 and shares the kernel's upper-half
//! entries. Anonymous VMAs are demand-zero: the `#PF` handler allocates a frame
//! and maps it on first touch. Physical VMAs are mapped eagerly.
//!
//! The current address space lives in [`CURRENT`] so the fault handler can map
//! a demand-zero page. [`install`] switches `CR3`; [`uninstall`] restores the
//! kernel tables and destroys the space. There is exactly one CPU and no TLB
//! shootdown in Phase 3.

use alloc::sync::Arc;
use alloc::vec::Vec;

use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_mm::paging::{PageTable, Permissions, Translation};
use centaur_mm::{PhysAddr, VirtAddr, VmError, Vma, VmaKind, VmaTree, PAGE_SIZE};

use crate::cpu;
use crate::mm::frame;
use crate::mm::paging::{self, KernelFrames};
use crate::vmo::Vmo;

/// One VMO mapping that keeps the object (and its frames) alive until the
/// address space is destroyed or the exact range is unmapped.
struct VmoPin {
    start: u64,
    end: u64,
    /// Ownership pin: the field is only read by `Drop`.
    _vmo: Arc<Vmo>,
}

/// A user address space.
pub struct AddressSpace {
    table: PageTable<KernelFrames>,
    vmas: VmaTree,
    vmo_pins: Vec<VmoPin>,
    pins: Vec<(u64, u64)>,
}

impl AddressSpace {
    /// Create an empty user address space sharing the kernel half.
    pub fn new_user() -> Option<Self> {
        let table = paging::fork_kernel_half()?;
        Some(Self {
            table,
            vmas: VmaTree::new(centaur_mm::Space::User),
            vmo_pins: Vec::new(),
            pins: Vec::new(),
        })
    }

    /// The physical PML4 root.
    pub fn root(&self) -> PhysAddr {
        self.table.root()
    }

    /// Borrow the VMA tree.
    pub fn vmas(&self) -> &VmaTree {
        &self.vmas
    }

    /// Record a demand-zero range.
    pub fn map_anon(
        &mut self,
        start: VirtAddr,
        length: u64,
        permissions: Permissions,
    ) -> Result<(), VmError> {
        self.vmas.map_anon(start, length, permissions)
    }

    /// Map one user page backed by `physical` with `permissions`.
    ///
    /// The caller is responsible for recording a VMA (via [`AddressSpace::map_anon`])
    /// so `unmap`/`destroy` free the frame and the fault handler sees the range.
    /// Used by the program loader to map individual file-backed frames.
    pub fn map_user_frame(
        &mut self,
        virtual_address: VirtAddr,
        physical: PhysAddr,
        permissions: Permissions,
    ) -> Result<(), VmError> {
        self.table
            .map(virtual_address, physical, permissions)
            .map_err(|_| VmError::InvalidRange)
    }

    /// Record and eagerly map a physically backed range.
    pub fn map_phys(
        &mut self,
        start: VirtAddr,
        physical: PhysAddr,
        length: u64,
        permissions: Permissions,
    ) -> Result<(), VmError> {
        self.vmas.map_phys(start, physical, length, permissions)?;
        let pages = length / PAGE_SIZE;
        for page in 0..pages {
            let virtual_address =
                VirtAddr::try_new(start.get() + page * PAGE_SIZE).ok_or(VmError::InvalidRange)?;
            let physical_address = physical
                .checked_add(page * PAGE_SIZE)
                .ok_or(VmError::InvalidRange)?;
            if self
                .table
                .map(virtual_address, physical_address, permissions)
                .is_err()
            {
                for rollback in 0..page {
                    let offset = rollback * PAGE_SIZE;
                    if let (Some(address), Some(_)) = (
                        VirtAddr::try_new(start.get() + offset),
                        physical.checked_add(offset),
                    ) {
                        let _ = self.table.unmap(address);
                    }
                }
                let _ = self.vmas.unmap(start, length);
                return Err(VmError::InvalidRange);
            }
        }
        cpu::flush_tlb();
        Ok(())
    }

    /// Record and eagerly map a range backed by `vmo`.
    ///
    /// The pin keeps the VMO (and its physical frames) alive even if userland
    /// drops the capability handle while the mapping still exists.
    pub fn map_vmo(
        &mut self,
        start: VirtAddr,
        physical: PhysAddr,
        length: u64,
        permissions: Permissions,
        vmo: Arc<Vmo>,
    ) -> Result<(), VmError> {
        self.map_phys(start, physical, length, permissions)?;
        let end = start
            .get()
            .checked_add(length)
            .ok_or(VmError::InvalidRange)?;
        self.vmo_pins.push(VmoPin {
            start: start.get(),
            end,
            _vmo: vmo,
        });
        Ok(())
    }

    /// Pin a mapped range so it can never be unmapped while registered.
    ///
    /// Every page must already be mapped. Returns [`VmError::Busy`] when any
    /// part of the range is already pinned.
    pub fn pin_range(&mut self, start: VirtAddr, length: u64) -> Result<(), VmError> {
        if length == 0
            || !start.get().is_multiple_of(PAGE_SIZE)
            || !length.is_multiple_of(PAGE_SIZE)
        {
            return Err(VmError::InvalidRange);
        }
        let end = start
            .get()
            .checked_add(length)
            .ok_or(VmError::InvalidRange)?;
        if end > centaur_mm::USER_SPACE_END {
            return Err(VmError::InvalidRange);
        }
        for page in 0..length / PAGE_SIZE {
            let address = start.get() + page * PAGE_SIZE;
            if self.vmas.find(address).is_none() {
                return Err(VmError::NotMapped);
            }
        }
        if self
            .pins
            .iter()
            .any(|&(pin_start, pin_end)| pin_start < end && start.get() < pin_end)
        {
            return Err(VmError::Busy);
        }
        self.pins.push((start.get(), end));
        Ok(())
    }

    /// Remove a registration pin. Unknown ranges are ignored.
    pub fn unpin_range(&mut self, start: u64, length: u64) {
        let Some(end) = start.checked_add(length) else {
            return;
        };
        self.pins
            .retain(|&(pin_start, pin_end)| !(pin_start >= start && pin_end <= end));
    }

    /// Remove a range, unmapping its pages and freeing anonymous frames.
    pub fn unmap(&mut self, start: VirtAddr, length: u64) -> Result<Vec<Vma>, VmError> {
        let end = start
            .get()
            .checked_add(length)
            .ok_or(VmError::InvalidRange)?;
        if self
            .pins
            .iter()
            .any(|&(pin_start, pin_end)| pin_start < end && start.get() < pin_end)
        {
            return Err(VmError::Busy);
        }
        let removed = self.vmas.unmap(start, length)?;
        // A pin is released only when the whole mapped range goes away. A
        // partial unmap keeps the VMO alive (and therefore the remaining
        // mapping valid); the pin is reclaimed when the space is destroyed.
        self.vmo_pins
            .retain(|pin| !(pin.start >= start.get() && pin.end <= end));
        for vma in &removed {
            for page in 0..vma.len() / PAGE_SIZE {
                let address = vma.start + page * PAGE_SIZE;
                let Some(virtual_address) = VirtAddr::try_new(address) else {
                    continue;
                };
                if let Ok(unmapped) = self.table.unmap(virtual_address) {
                    if matches!(vma.kind, VmaKind::Anonymous) {
                        let _ = frame::free_frame(unmapped.physical);
                    }
                }
            }
        }
        cpu::flush_tlb();
        Ok(removed)
    }

    /// Change permissions of an existing range.
    pub fn protect(
        &mut self,
        start: VirtAddr,
        length: u64,
        permissions: Permissions,
    ) -> Result<(), VmError> {
        let affected = self.vmas.protect(start, length, permissions)?;
        for vma in &affected {
            for page in 0..vma.len() / PAGE_SIZE {
                let address = vma.start + page * PAGE_SIZE;
                let Some(virtual_address) = VirtAddr::try_new(address) else {
                    continue;
                };
                // Demand-zero pages that are not present yet inherit the VMA's
                // new permissions when they are finally mapped.
                let _ = self.table.protect(virtual_address, permissions);
            }
        }
        cpu::flush_tlb();
        Ok(())
    }

    /// Translate an address in this space (independent of the active `CR3`).
    pub fn translate(&self, address: VirtAddr) -> Option<Translation> {
        self.table.translate(address)
    }

    /// Handle a fault in this space. Returns `true` when the fault was a
    /// demand-zero page and has been resolved.
    pub fn handle_fault(&mut self, address: u64, write: bool) -> bool {
        let Some(vma) = self.vmas.find(address) else {
            return false;
        };
        if write && !vma.permissions.is_writable() {
            return false;
        }
        let Some(page) = VirtAddr::try_new(address & !(PAGE_SIZE - 1)) else {
            return false;
        };
        if self.table.translate(page).is_some() {
            // A present page faulted for protection; only the usercopy fixup
            // table may recover from that.
            return false;
        }
        match vma.kind {
            VmaKind::Anonymous => {
                let Some(physical) = frame::alloc_frame() else {
                    return false;
                };
                if self.table.map(page, physical, vma.permissions).is_err() {
                    let _ = frame::free_frame(physical);
                    return false;
                }
            }
            VmaKind::Physical(_) => {
                let Some(physical) = vma.physical_at(address) else {
                    return false;
                };
                let physical = physical.align_down(PAGE_SIZE);
                if self.table.map(page, physical, vma.permissions).is_err() {
                    return false;
                }
            }
        }
        cpu::invlpg(page.get());
        true
    }

    /// Switch `CR3` to this address space.
    #[allow(dead_code)] // install() performs the switch during the Phase 3 tests
    pub fn activate(&self) {
        cpu::write_cr3(self.root().get());
    }

    /// Free every user page and page table. The caller must already have
    /// switched back to the kernel `CR3`.
    pub fn destroy(self) {
        let Self {
            mut table,
            vmas,
            vmo_pins,
            pins,
        } = self;
        for vma in vmas.iter() {
            for page in 0..vma.len() / PAGE_SIZE {
                let address = vma.start + page * PAGE_SIZE;
                let Some(virtual_address) = VirtAddr::try_new(address) else {
                    continue;
                };
                if let Ok(unmapped) = table.unmap(virtual_address) {
                    if matches!(vma.kind, VmaKind::Anonymous) {
                        let _ = frame::free_frame(unmapped.physical);
                    }
                }
            }
        }
        table.free_tables_lower_half();
        // Dropping the pins releases the VMO frames now that no user mapping
        // can reach them.
        drop(vmo_pins);
        drop(pins);
        info!(target: "vm", "address space destroyed");
    }
}

/// The installed user address space, if any.
static CURRENT: IrqSpinLock<Option<AddressSpace>> = IrqSpinLock::new(None);

/// Install `space` and switch to it.
pub fn install(space: AddressSpace) -> bool {
    if CURRENT.lock().is_some() {
        warn!(target: "vm", "an address space is already installed");
        return false;
    }
    let root = space.root().get();
    *CURRENT.lock() = Some(space);
    cpu::write_cr3(root);
    true
}

/// Restore the kernel `CR3` and destroy the installed space.
pub fn uninstall() -> bool {
    cpu::write_cr3(paging::root().get());
    let space = CURRENT.lock().take();
    match space {
        Some(space) => {
            space.destroy();
            true
        }
        None => false,
    }
}

/// Run `f` with the installed address space.
pub fn with_current<R>(f: impl FnOnce(&mut AddressSpace) -> R) -> Option<R> {
    CURRENT.lock().as_mut().map(f)
}

/// Handle a page fault in the installed space, if any.
pub fn handle_page_fault(address: u64, write: bool) -> bool {
    let mut guard = CURRENT.lock();
    guard
        .as_mut()
        .map(|space| space.handle_fault(address, write))
        .unwrap_or(false)
}

/// Whether a user address space is currently installed.
pub fn is_installed() -> bool {
    CURRENT.lock().is_some()
}
