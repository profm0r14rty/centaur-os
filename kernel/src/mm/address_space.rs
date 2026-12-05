//! User address spaces.
//!
//! An [`AddressSpace`] owns a lower-half PML4 and shares the kernel's upper-half
//! entries. Anonymous VMAs are demand-zero: the `#PF` handler allocates a frame
//! and maps it on first touch. Physical VMAs are mapped eagerly.
//!
//! # Concurrency
//!
//! Several threads of one process may run on different CPUs. The page table,
//! VMA tree, pins, and accounting live behind one interrupt-safe lock; the PML4
//! root is immutable and read without the lock. Every PTE change is followed by
//! a targeted TLB shootdown to [`AddressSpace::cpus`], the CPUs that currently
//! have this root loaded.
//!
//! # CPU mask protocol
//!
//! The scheduler calls [`AddressSpace::attach_cpu`] *before* writing `CR3` and
//! [`AddressSpace::detach_cpu`] *after* switching away. A shooter that reads the
//! mask after its PTE update therefore either includes the CPU (and waits for
//! its flush) or the CPU loads `CR3` after the update and cannot have cached the
//! old translation. Without PCID, a `CR3` write invalidates the old non-global
//! entries, so detach-after-switch is safe.
//!
//! The global [`CURRENT`] is kept only for the synthetic kernel self-test; real
//! user faults resolve the running thread's process.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_mm::paging::{PageTable, Permissions, Translation};
use centaur_mm::{PhysAddr, VirtAddr, VmError, Vma, VmaKind, VmaTree, PAGE_SIZE};

use crate::cpu;
use crate::mm::frame;
use crate::mm::paging::{self, KernelFrames};
use crate::mm::tlb;
use crate::vmo::Vmo;

/// Upper bound on the bytes one user address space may map.
pub const MAX_MAPPED_BYTES: u64 = crate::limits::MAX_MAPPED_BYTES_PER_PROCESS;

/// One VMO mapping that keeps the object (and its frames) alive until the
/// address space is destroyed or the exact range is unmapped.
struct VmoPin {
    start: u64,
    end: u64,
    /// Ownership pin: the field is only read by `Drop`.
    _vmo: Arc<Vmo>,
}

/// The state protected by an address space's lock.
struct SpaceInner {
    table: PageTable<KernelFrames>,
    vmas: VmaTree,
    vmo_pins: Vec<VmoPin>,
    pins: Vec<(u64, u64, u32)>,
    mapped_bytes: u64,
}

/// A user address space.
pub struct AddressSpace {
    root: PhysAddr,
    cpus: AtomicU64,
    destroyed: AtomicBool,
    inner: IrqSpinLock<SpaceInner>,
}

impl AddressSpace {
    /// Create an empty user address space sharing the kernel half.
    pub fn new_user() -> Option<Self> {
        let table = paging::fork_kernel_half()?;
        let root = table.root();
        Some(Self {
            root,
            cpus: AtomicU64::new(0),
            destroyed: AtomicBool::new(false),
            inner: IrqSpinLock::new(SpaceInner {
                table,
                vmas: VmaTree::new(centaur_mm::Space::User),
                vmo_pins: Vec::new(),
                pins: Vec::new(),
                mapped_bytes: 0,
            }),
        })
    }

    /// The physical PML4 root.
    pub fn root(&self) -> PhysAddr {
        self.root
    }

    /// CPUs that may currently have this root in `CR3`.
    pub fn cpus(&self) -> u64 {
        self.cpus.load(Ordering::Acquire)
    }

    /// Record that `cpu` is about to load this root.
    pub fn attach_cpu(&self, cpu: u32) {
        if cpu < 64 {
            self.cpus.fetch_or(1u64 << cpu, Ordering::AcqRel);
        }
    }

    /// Record that `cpu` has switched away from this root.
    pub fn detach_cpu(&self, cpu: u32) {
        if cpu < 64 {
            self.cpus.fetch_and(!(1u64 << cpu), Ordering::AcqRel);
        }
    }

    /// Bytes currently described by VMAs.
    pub fn mapped_bytes(&self) -> u64 {
        self.inner.lock().mapped_bytes
    }

    /// Run `f` with the VMA tree while the address-space lock is held.
    #[cfg(feature = "selftest")]
    pub fn with_vmas<R>(&self, f: impl FnOnce(&VmaTree) -> R) -> R {
        f(&self.inner.lock().vmas)
    }

    /// The VMA containing `address`, if any.
    pub fn vma_at(&self, address: u64) -> Option<Vma> {
        self.inner.lock().vmas.find(address)
    }

    /// Whether `address` is covered by a VMA.
    pub fn contains_mapping(&self, address: u64) -> bool {
        self.inner.lock().vmas.find(address).is_some()
    }

    /// Record a demand-zero range.
    pub fn map_anon(
        &self,
        start: VirtAddr,
        length: u64,
        permissions: Permissions,
    ) -> Result<(), VmError> {
        let mut inner = self.inner.lock();
        check_mapped_limit(inner.mapped_bytes, length)?;
        inner.vmas.map_anon(start, length, permissions)?;
        inner.mapped_bytes = inner.mapped_bytes.saturating_add(length);
        Ok(())
    }

    /// Map one user page backed by `physical` with `permissions`.
    ///
    /// The caller is responsible for recording a VMA (via [`AddressSpace::map_anon`])
    /// so `unmap`/`destroy` free the frame and the fault handler sees the range.
    /// Used by the program loader to map individual file-backed frames.
    pub fn map_user_frame(
        &self,
        virtual_address: VirtAddr,
        physical: PhysAddr,
        permissions: Permissions,
    ) -> Result<(), VmError> {
        self.inner
            .lock()
            .table
            .map(virtual_address, physical, permissions)
            .map_err(|_| VmError::InvalidRange)
    }

    /// Record and eagerly map a physically backed range.
    pub fn map_phys(
        &self,
        start: VirtAddr,
        physical: PhysAddr,
        length: u64,
        permissions: Permissions,
    ) -> Result<(), VmError> {
        let mut inner = self.inner.lock();
        check_mapped_limit(inner.mapped_bytes, length)?;
        inner.vmas.map_phys(start, physical, length, permissions)?;
        let pages = length / PAGE_SIZE;
        for page in 0..pages {
            let virtual_address =
                VirtAddr::try_new(start.get() + page * PAGE_SIZE).ok_or(VmError::InvalidRange)?;
            let physical_address = physical
                .checked_add(page * PAGE_SIZE)
                .ok_or(VmError::InvalidRange)?;
            if inner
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
                        let _ = inner.table.unmap(address);
                    }
                }
                let _ = inner.vmas.unmap(start, length);
                return Err(VmError::InvalidRange);
            }
        }
        inner.mapped_bytes = inner.mapped_bytes.saturating_add(length);
        drop(inner);
        tlb::flush_mask(self.cpus());
        Ok(())
    }

    /// Record and eagerly map a range backed by `vmo`.
    ///
    /// The pin keeps the VMO (and its physical frames) alive even if userland
    /// drops the capability handle while the mapping still exists.
    pub fn map_vmo(
        &self,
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
        self.inner.lock().vmo_pins.push(VmoPin {
            start: start.get(),
            end,
            _vmo: vmo,
        });
        Ok(())
    }

    /// Pin a mapped range so it can never be unmapped while registered.
    ///
    /// Every page must already be mapped. A pin is reference counted: pinning an
    /// already pinned range increments its count, while a partially overlapping
    /// range returns [`VmError::Busy`]. Asynchronous ring operations use a
    /// transient pin per operation, and a registered buffer may legitimately
    /// cover the same pages.
    pub fn pin_range(&self, start: VirtAddr, length: u64) -> Result<(), VmError> {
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
        let mut inner = self.inner.lock();
        for page in 0..length / PAGE_SIZE {
            let address = start.get() + page * PAGE_SIZE;
            if inner.vmas.find(address).is_none() {
                return Err(VmError::NotMapped);
            }
        }
        if let Some(index) = inner
            .pins
            .iter()
            .position(|&(pin_start, pin_end, _)| pin_start < end && start.get() < pin_end)
        {
            let (pin_start, pin_end, count) = inner.pins[index];
            if pin_start != start.get() || pin_end != end {
                return Err(VmError::Busy);
            }
            inner.pins[index] = (pin_start, pin_end, count.saturating_add(1));
            return Ok(());
        }
        inner.pins.push((start.get(), end, 1));
        Ok(())
    }

    /// Drop one reference on a pin and release it when the count reaches zero.
    /// Unknown ranges are ignored.
    pub fn unpin_range(&self, start: u64, length: u64) {
        let Some(end) = start.checked_add(length) else {
            return;
        };
        let mut inner = self.inner.lock();
        let Some(index) = inner
            .pins
            .iter()
            .position(|&(pin_start, pin_end, _)| pin_start == start && pin_end == end)
        else {
            return;
        };
        let (pin_start, pin_end, count) = inner.pins[index];
        if count > 1 {
            inner.pins[index] = (pin_start, pin_end, count - 1);
        } else {
            inner.pins.remove(index);
        }
    }

    /// Remove a range, unmapping its pages and freeing anonymous frames.
    pub fn unmap(&self, start: VirtAddr, length: u64) -> Result<Vec<Vma>, VmError> {
        let end = start
            .get()
            .checked_add(length)
            .ok_or(VmError::InvalidRange)?;
        let mut inner = self.inner.lock();
        if inner
            .pins
            .iter()
            .any(|&(pin_start, pin_end, _)| pin_start < end && start.get() < pin_end)
        {
            return Err(VmError::Busy);
        }
        let removed = inner.vmas.unmap(start, length)?;
        // A pin is released only when the whole mapped range goes away. A
        // partial unmap keeps the VMO alive (and therefore the remaining
        // mapping valid); the pin is reclaimed when the space is destroyed.
        inner
            .vmo_pins
            .retain(|pin| !(pin.start >= start.get() && pin.end <= end));
        for vma in &removed {
            for page in 0..vma.len() / PAGE_SIZE {
                let address = vma.start + page * PAGE_SIZE;
                let Some(virtual_address) = VirtAddr::try_new(address) else {
                    continue;
                };
                if let Ok(unmapped) = inner.table.unmap(virtual_address) {
                    if matches!(vma.kind, VmaKind::Anonymous) {
                        let _ = frame::free_frame(unmapped.physical);
                    }
                }
            }
        }
        inner.mapped_bytes = inner.mapped_bytes.saturating_sub(length);
        drop(inner);
        tlb::flush_mask(self.cpus());
        Ok(removed)
    }

    /// Change permissions of an existing range.
    #[cfg(feature = "selftest")]
    pub fn protect(
        &self,
        start: VirtAddr,
        length: u64,
        permissions: Permissions,
    ) -> Result<(), VmError> {
        let end = start
            .get()
            .checked_add(length)
            .ok_or(VmError::InvalidRange)?;
        let mut inner = self.inner.lock();
        // A worker copying an asynchronous operation through the direct map must
        // not observe a protection change underneath it.
        if inner
            .pins
            .iter()
            .any(|&(pin_start, pin_end, _)| pin_start < end && start.get() < pin_end)
        {
            return Err(VmError::Busy);
        }
        let affected = inner.vmas.protect(start, length, permissions)?;
        for vma in &affected {
            for page in 0..vma.len() / PAGE_SIZE {
                let address = vma.start + page * PAGE_SIZE;
                let Some(virtual_address) = VirtAddr::try_new(address) else {
                    continue;
                };
                // Demand-zero pages that are not present yet inherit the VMA's
                // new permissions when they are finally mapped.
                let _ = inner.table.protect(virtual_address, permissions);
            }
        }
        drop(inner);
        tlb::flush_mask(self.cpus());
        Ok(())
    }

    /// Translate an address in this space (independent of the active `CR3`).
    pub fn translate(&self, address: VirtAddr) -> Option<Translation> {
        self.inner.lock().table.translate(address)
    }

    /// Handle a fault in this space. Returns `true` when the fault was a
    /// demand-zero page and has been resolved.
    pub fn handle_fault(&self, address: u64, write: bool) -> bool {
        let mut inner = self.inner.lock();
        let Some(vma) = inner.vmas.find(address) else {
            return false;
        };
        if write && !vma.permissions.is_writable() {
            return false;
        }
        let Some(page) = VirtAddr::try_new(address & !(PAGE_SIZE - 1)) else {
            return false;
        };
        if inner.table.translate(page).is_some() {
            // A present page faulted for protection; only the usercopy fixup
            // table may recover from that.
            return false;
        }
        match vma.kind {
            VmaKind::Anonymous => {
                let Some(physical) = frame::alloc_frame() else {
                    return false;
                };
                if inner.table.map(page, physical, vma.permissions).is_err() {
                    let _ = frame::free_frame(physical);
                    return false;
                }
            }
            VmaKind::Physical(_) => {
                let Some(physical) = vma.physical_at(address) else {
                    return false;
                };
                let physical = physical.align_down(PAGE_SIZE);
                if inner.table.map(page, physical, vma.permissions).is_err() {
                    return false;
                }
            }
        }
        drop(inner);
        cpu::invlpg(page.get());
        true
    }

    /// Switch `CR3` to this address space.
    #[allow(dead_code)] // install() performs the switch during the kernel tests
    pub fn activate(&self) {
        cpu::write_cr3(self.root.get());
    }

    /// Free every user page and page table.
    ///
    /// The caller must have switched every CPU away from this root. This is the
    /// exactly-once teardown; calling it twice leaves the dummy root in place and
    /// frees nothing.
    pub fn teardown(&mut self) {
        if self.destroyed.swap(true, Ordering::AcqRel) {
            return;
        }
        let mask = self.cpus.load(Ordering::Acquire);
        if mask != 0 {
            warn!(
                target: "vm",
                "tearing down address space {:#x} while cpus {:#b} still have it loaded",
                self.root.get(),
                mask
            );
        }
        let mut inner = self.inner.lock();
        let vmas = core::mem::replace(&mut inner.vmas, VmaTree::new(centaur_mm::Space::User));
        for vma in vmas.iter() {
            for page in 0..vma.len() / PAGE_SIZE {
                let address = vma.start + page * PAGE_SIZE;
                let Some(virtual_address) = VirtAddr::try_new(address) else {
                    continue;
                };
                if let Ok(unmapped) = inner.table.unmap(virtual_address) {
                    if matches!(vma.kind, VmaKind::Anonymous) {
                        let _ = frame::free_frame(unmapped.physical);
                    }
                }
            }
        }
        let table = core::mem::replace(
            &mut inner.table,
            PageTable::new(PhysAddr::ZERO, KernelFrames),
        );
        table.free_tables_lower_half();
        inner.vmas = VmaTree::new(centaur_mm::Space::User);
        inner.mapped_bytes = 0;
        // Dropping the pins releases the VMO frames now that no user mapping
        // can reach them.
        inner.vmo_pins.clear();
        inner.pins.clear();
        drop(inner);
        self.cpus.store(0, Ordering::Release);
        info!(target: "vm", "address space destroyed");
    }

    /// Consume the space after tearing it down.
    #[cfg(feature = "selftest")]
    pub fn destroy(mut self) {
        self.teardown();
    }
}

/// Reject a mapping that would exceed [`MAX_MAPPED_BYTES`].
fn check_mapped_limit(current: u64, additional: u64) -> Result<(), VmError> {
    current
        .checked_add(additional)
        .filter(|total| *total <= MAX_MAPPED_BYTES)
        .map(|_| ())
        .ok_or(VmError::InvalidRange)
}

/// The installed user address space, if any.
///
/// This is used only by the kernel's synthetic address-space self-test. Real
/// user threads use their process's address space through their `Thread`
/// pointer and may run on several CPUs at once.
static CURRENT: IrqSpinLock<Option<AddressSpace>> = IrqSpinLock::new(None);

/// Install `space` and switch to it (kernel self-test only).
#[cfg(feature = "selftest")]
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
#[cfg(feature = "selftest")]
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

/// Run `f` with the installed space (kernel self-test only).
#[cfg(feature = "selftest")]
pub fn with_current<R>(f: impl FnOnce(&AddressSpace) -> R) -> Option<R> {
    CURRENT.lock().as_ref().map(f)
}

/// Handle a page fault in the installed synthetic space, if any.
pub fn handle_page_fault(address: u64, write: bool) -> bool {
    let mut guard = CURRENT.lock();
    guard
        .as_mut()
        .map(|space| space.handle_fault(address, write))
        .unwrap_or(false)
}

/// Whether a synthetic address space is currently installed.
#[cfg(feature = "selftest")]
pub fn is_installed() -> bool {
    CURRENT.lock().is_some()
}
