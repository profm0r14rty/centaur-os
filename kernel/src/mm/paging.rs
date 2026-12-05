//! Kernel page tables and the switch to our own address space.
//!
//! The physical frame allocator supplies zeroed table frames; this module
//! implements [`FrameAccess`] by reading and writing them through the higher-half
//! direct map. A fresh PML4 is built with the HHDM, the kernel image with exact
//! section permissions, the device window, the framebuffer window, and the
//! kernel stacks. `CR3` and `RSP` are then switched together by a trampoline so
//! the old Limine stack does not need to be mapped in the new tree.
//!
//! # No recursive mapping
//!
//! Page-table pages are addressed by physical frame through the HHDM. No PML4
//! slot points at the PML4 itself. This keeps the kernel half shareable with
//! future address spaces (copy the upper PML4 entries) and avoids reserving a
//! fixed self-map slot. See ADR-0008.

use core::sync::atomic::{AtomicU64, Ordering};

use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
#[cfg(feature = "selftest")]
use centaur_mm::paging::Translation;
use centaur_mm::paging::{Entry, FrameAccess, MapError, PageTable, Permissions};
use centaur_mm::{PhysAddr, VirtAddr, PAGE_SIZE};

use crate::cpu;
use crate::mm::{frame, stack};

/// Base of the kernel image.
pub const KERNEL_BASE: u64 = 0xffff_ffff_8000_0000;
/// Framebuffer window (write-combining).
pub const FB_BASE: u64 = 0xffff_b000_0000_0000;
/// MMIO mapping window (no fixed physical alias; each device is mapped inside).
pub const IO_BASE: u64 = 0xffff_c000_0000_0000;
/// Size of the virtual MMIO window (1 GiB of address space, not memory).
pub const IO_SIZE: u64 = 1 << 30;
/// Kernel stacks with guard pages.
pub const KSTACK_BASE: u64 = 0xffff_d000_0000_0000;
/// Kernel heap.
#[allow(dead_code)] // used by the heap in MG 3.3
pub const HEAP_BASE: u64 = 0xffff_e000_0000_0000;
/// Size of the kernel heap virtual region (1 GiB).
#[allow(dead_code)] // used by the heap in MG 3.3
pub const HEAP_SIZE: u64 = 1 << 30;

/// `IA32_PAT`: WB, WT, UC-, UC, WC, then reserved entries as UC.
///
/// Entry values use the architectural memory-type encoding (0 = UC,
/// 1 = WC, 4 = WT, 6 = WB, 7 = UC-). Index 4 is write-combining.
///
/// Every byte must name a supported memory type: writing a reserved value
/// (for example 2) to `IA32_PAT` raises `#GP` on real CPUs and under KVM.
const PAT_VALUE: u64 = 0x0000_0001_0007_0406;

/// The kernel frame source: allocate from `mm::frame`, access through the HHDM.
#[derive(Clone, Copy, Debug, Default)]
pub struct KernelFrames;

impl FrameAccess for KernelFrames {
    fn alloc_frame(&mut self) -> Option<PhysAddr> {
        frame::alloc_frame()
    }

    fn free_frame(&mut self, frame: PhysAddr) {
        let _ = frame::free_frame(frame);
    }

    fn read(&self, frame: PhysAddr, index: usize) -> u64 {
        let Some(virtual_address) = frame::phys_to_virt(frame) else {
            return 0;
        };
        let address = virtual_address.get() + (index as u64 * 8);
        // SAFETY: `virtual_address` is the direct map of an allocated
        // page-table frame; `index` is < 512 for every caller.
        unsafe { core::ptr::read_volatile(address as *const u64) }
    }

    fn write(&mut self, frame: PhysAddr, index: usize, value: u64) {
        let Some(virtual_address) = frame::phys_to_virt(frame) else {
            return;
        };
        let address = virtual_address.get() + (index as u64 * 8);
        // SAFETY: as in `read`; the frame is exclusively owned as a page table.
        unsafe { core::ptr::write_volatile(address as *mut u64, value) }
    }
}

/// Framebuffer physical range to map write-combining.
#[derive(Clone, Copy, Debug)]
pub struct FramebufferMap {
    /// Physical base address of the framebuffer.
    pub physical: u64,
    /// Number of bytes to map.
    pub size: u64,
}

/// What the boot code needs after building the first address space.
#[derive(Clone, Copy, Debug)]
pub struct BootMapping {
    /// Physical root frame to load into `CR3`.
    pub root: PhysAddr,
    /// Top of the bootstrap stack (exclusive).
    pub stack_top: u64,
}

/// The active kernel page tables.
static TABLES: IrqSpinLock<Option<PageTable<KernelFrames>>> = IrqSpinLock::new(None);
/// Physical root of the active kernel tables.
static ROOT: AtomicU64 = AtomicU64::new(0);
/// The Limine `CR3` captured immediately before the switch.
static OLD_CR3: AtomicU64 = AtomicU64::new(0);
/// Framebuffer virtual mapping size, zero when absent.
static FB_MAPPED: AtomicU64 = AtomicU64::new(0);
/// Offset of the framebuffer's first pixel inside the mapped page range.
static FB_OFFSET: AtomicU64 = AtomicU64::new(0);

extern "C" {
    static __text_start: u8;
    static __rodata_start: u8;
    static __data_start: u8;
    static __bss_start: u8;
    static __kernel_end: u8;
}

// Register/stack contract:
//   RDI = new CR3, RSI = new RSP, RDX = continuation address.
// No memory access occurs between the CR3 write and the stack switch; the next
// instructions execute from the kernel image, which is mapped identically in
// both trees. The continuation is entered with RSP % 16 == 8, matching the
// SysV ABI, and a zero return address so a backtrace stops.
#[unsafe(naked)]
unsafe extern "C" fn centaur_switch_page_tables(_cr3: u64, _stack: u64, _continuation: u64) -> ! {
    core::arch::naked_asm!(
        "mov cr3, rdi",
        "mov rsp, rsi",
        "mov qword ptr [rsp], 0",
        "xor rbp, rbp",
        "jmp rdx",
    );
}

/// Build the kernel's page tables and allocate the bootstrap/IST stacks.
///
/// Returns the root and bootstrap stack top, or `None` when the frame allocator
/// has no memory or the platform description is incomplete.
pub fn init(
    hhdm: u64,
    executable_physical: u64,
    executable_virtual: u64,
    highest_physical: u64,
    framebuffer: Option<FramebufferMap>,
) -> Option<BootMapping> {
    if hhdm == 0 || executable_physical == 0 || executable_virtual == 0 {
        warn!(target: "paging", "cannot build page tables without HHDM/executable bases");
        return None;
    }
    let hhdm = centaur_mm::Hhdm::new(hhdm)?;

    configure_pat();

    let root = frame::alloc_frame()?;
    let mut table = PageTable::new(root, KernelFrames);

    let one_gigabyte = cpu::cpuid(0x8000_0001, 0).edx_bit(26);
    let map_end = highest_physical
        .max(0x1_0000_0000)
        .checked_add((1 << 21) - 1)?
        & !((1 << 21) - 1);
    let mut physical = 0u64;
    let mut pages_1g = 0usize;
    let mut pages_2m = 0usize;
    let mut pages_4k = 0usize;
    while physical < map_end {
        let remaining = map_end - physical;
        let virtual_address = hhdm.phys_to_virt(PhysAddr::new(physical))?;
        if one_gigabyte
            && remaining >= (1 << 30)
            && physical.is_multiple_of(1 << 30)
            && hhdm.offset().is_multiple_of(1 << 30)
        {
            table
                .map_1g(
                    virtual_address,
                    PhysAddr::new(physical),
                    Permissions::kernel_data(),
                )
                .ok()?;
            physical += 1 << 30;
            pages_1g += 1;
        } else if remaining >= (1 << 21) && hhdm.offset().is_multiple_of(1 << 21) {
            table
                .map_2m(
                    virtual_address,
                    PhysAddr::new(physical),
                    Permissions::kernel_data(),
                )
                .ok()?;
            physical += 1 << 21;
            pages_2m += 1;
        } else {
            table
                .map(
                    virtual_address,
                    PhysAddr::new(physical),
                    Permissions::kernel_data(),
                )
                .ok()?;
            physical += PAGE_SIZE;
            pages_4k += 1;
        }
    }
    info!(
        target: "paging",
        "HHDM {:#x}-{:#x}: {} x 1G, {} x 2M, {} x 4K pages",
        hhdm.offset(),
        hhdm.offset() + map_end,
        pages_1g,
        pages_2m,
        pages_4k,
    );

    if map_kernel(&mut table, executable_physical, executable_virtual).is_none() {
        warn!(target: "paging", "kernel section mapping failed");
        return None;
    }
    if protect_kernel_hhdm_alias(&mut table, hhdm, executable_physical, executable_virtual)
        .is_none()
    {
        warn!(target: "paging", "kernel HHDM alias protection failed");
        return None;
    }
    if let Some(framebuffer) = framebuffer {
        if map_framebuffer(&mut table, framebuffer).is_none() {
            warn!(target: "paging", "framebuffer mapping failed");
            return None;
        }
    }

    let Some(boot) = stack::init(&mut table) else {
        warn!(target: "paging", "stack allocation failed");
        return None;
    };

    *TABLES.lock() = Some(table);
    ROOT.store(root.get(), Ordering::Release);
    Some(BootMapping {
        root,
        stack_top: boot.boot_top,
    })
}

/// Switch `CR3` and `RSP` to the new address space, then call `continuation`.
///
/// This function never returns to the caller's stack or page tables.
pub fn activate(mapping: BootMapping, continuation: extern "C" fn() -> !) -> ! {
    let old = cpu::read_cr3() & !0xFFF;
    OLD_CR3.store(old, Ordering::Release);
    // SAFETY: the new root is a page-table frame built above, the stack top is
    // mapped RW+NX in it, and the continuation is in the kernel `.text` mapped
    // identically in both trees. The asm block never returns.
    unsafe {
        centaur_switch_page_tables(
            mapping.root.get(),
            mapping.stack_top - 8,
            continuation as usize as u64,
        )
    }
}

/// Verify that the bootstrap processor runs on the kernel's own page tables.
///
/// The abandoned Limine PML4 is *not* destroyed here: parked APs still execute
/// with it as their `CR3` until the SMP bring-up path releases them. Once every
/// CPU has switched, [`release_boot_tables`] zeroes the old root.
pub fn verify_switch() -> bool {
    let expected = root().get();
    let current = cpu::read_cr3() & !0xFFF;
    let old = OLD_CR3.load(Ordering::Acquire);
    if expected == 0 || current != expected {
        warn!(
            target: "paging",
            "CR3 mismatch: expected {:#x}, current {:#x}",
            expected,
            current
        );
        return false;
    }
    let _ = old;
    crate::kqtest!("QTEST: cr3 switched old={:#x} new={:#x}", old, expected);
    true
}

/// Destroy the abandoned top-level Limine page table.
///
/// Must only run after every CPU (including released APs) has loaded the
/// kernel root. Zeroing the old PML4 is the practical proof that no later code
/// walks it: a stale `CR3` would fault immediately. Returns `false` when the
/// table was already released or the old root is unknown.
pub fn release_boot_tables() -> bool {
    let old = OLD_CR3.swap(0, Ordering::AcqRel) & !0xFFF;
    if old == 0 || old == root().get() {
        return false;
    }
    if let Some(hhdm) = frame::hhdm() {
        frame::zero_frame(hhdm, PhysAddr::new(old));
    }
    cpu::flush_tlb();
    crate::kqtest!("QTEST: limine tables unused");
    true
}

/// The active kernel root frame.
pub fn root() -> PhysAddr {
    PhysAddr::new(ROOT.load(Ordering::Acquire))
}

/// Map one 4 KiB kernel page and invalidate its TLB entry.
pub fn map(
    virtual_address: VirtAddr,
    physical: PhysAddr,
    permissions: Permissions,
) -> Result<(), MapError> {
    let result = {
        let mut guard = TABLES.lock();
        guard
            .as_mut()
            .ok_or(MapError::NotInitialised)?
            .map(virtual_address, physical, permissions)
    };
    if result.is_ok() {
        super::tlb::flush_all();
    }
    result
}

/// Map a range of 4 KiB kernel pages.
pub fn map_range(
    virtual_address: VirtAddr,
    physical: PhysAddr,
    pages: usize,
    permissions: Permissions,
) -> Result<(), MapError> {
    let result = {
        let mut guard = TABLES.lock();
        guard.as_mut().ok_or(MapError::NotInitialised)?.map_range(
            virtual_address,
            physical,
            pages,
            permissions,
        )
    };
    if result.is_ok() {
        super::tlb::flush_all();
    }
    result
}

/// Remove a 4 KiB kernel mapping.
pub fn unmap(virtual_address: VirtAddr) -> Result<centaur_mm::Unmapped, MapError> {
    let result = {
        let mut guard = TABLES.lock();
        guard
            .as_mut()
            .ok_or(MapError::NotInitialised)?
            .unmap(virtual_address)
    };
    if result.is_ok() {
        super::tlb::flush_all();
    }
    result
}

/// Remove a run of 4 KiB kernel mappings with one TLB shootdown.
///
/// General API; the stack reaper uses the local variant because its virtual
/// range is never reused. The stress TLB test uses this one.
#[cfg_attr(not(feature = "qtest-stress"), allow(dead_code))]
pub fn unmap_pages(base: VirtAddr, pages: usize) -> Result<(), MapError> {
    unmap_pages_impl(base, pages, true)
}

/// Remove a run of device mappings without returning the physical pages to the
/// frame allocator.
///
/// `unmap_pages` is for kernel-owned RAM (stacks): it frees each leaf frame.
/// Device pages belong to firmware and must never enter the frame bitmap, so
/// driver detach uses this variant instead. Page-table frames are kept; they
/// are shared with neighbouring mappings in the MMIO window.
pub fn unmap_device_pages(base: VirtAddr, pages: usize) -> Result<(), MapError> {
    let result = {
        let mut guard = TABLES.lock();
        let table = guard.as_mut().ok_or(MapError::NotInitialised)?;
        let mut outcome = Ok(());
        for index in 0..pages {
            let Some(address) = base.get().checked_add(index as u64 * PAGE_SIZE) else {
                outcome = Err(MapError::InvalidAddress);
                break;
            };
            let Some(virtual_address) = VirtAddr::try_new(address) else {
                outcome = Err(MapError::InvalidAddress);
                break;
            };
            if let Err(error) = table.unmap(virtual_address) {
                outcome = Err(error);
                break;
            }
        }
        outcome
    };
    // Always invalidate after touching PTEs, even on a partial unmap.
    super::tlb::flush_all();
    result
}

/// Remove a run of kernel mappings and flush only this CPU.
///
/// Kernel stacks are carved from a monotonic virtual region: a freed range is
/// never handed out again, so no other CPU can ever touch that address and a
/// cross-CPU shootdown is unnecessary. The local flush is still required before
/// the frames are returned to the allocator.
#[allow(dead_code)] // only the deferred stack reclaimer calls this today
pub fn unmap_pages_local(base: VirtAddr, pages: usize) -> Result<(), MapError> {
    unmap_pages_impl(base, pages, false)
}

fn unmap_pages_impl(base: VirtAddr, pages: usize, shootdown: bool) -> Result<(), MapError> {
    const BATCH: usize = 64;
    let mut remaining = pages;
    let mut address = base.get();
    while remaining > 0 {
        let count = remaining.min(BATCH);
        let mut frames = [centaur_mm::PhysAddr::new(0); BATCH];
        {
            let mut guard = TABLES.lock();
            let table = guard.as_mut().ok_or(MapError::NotInitialised)?;
            for (index, frame) in frames.iter_mut().take(count).enumerate() {
                let page_address = address + (index as u64) * centaur_mm::PAGE_SIZE;
                let Some(virtual_address) = VirtAddr::try_new(page_address) else {
                    return Err(MapError::NotInitialised);
                };
                *frame = table.unmap(virtual_address)?.physical;
            }
        }
        if shootdown {
            super::tlb::flush_all();
        } else {
            cpu::flush_tlb();
        }
        for frame in frames.iter().take(count) {
            let _ = frame::free_frame(*frame);
        }
        address = address.wrapping_add((count as u64) * centaur_mm::PAGE_SIZE);
        remaining -= count;
    }
    Ok(())
}

/// Change a 4 KiB kernel mapping's permissions.
#[cfg(feature = "selftest")]
pub fn protect(virtual_address: VirtAddr, permissions: Permissions) -> Result<(), MapError> {
    let result = {
        let mut guard = TABLES.lock();
        guard
            .as_mut()
            .ok_or(MapError::NotInitialised)?
            .protect(virtual_address, permissions)
    };
    if result.is_ok() {
        super::tlb::flush_all();
    }
    result
}

/// Translate a kernel virtual address.
#[cfg(feature = "selftest")]
pub fn translate(virtual_address: VirtAddr) -> Option<Translation> {
    TABLES
        .lock()
        .as_ref()
        .and_then(|table| table.translate(virtual_address))
}

/// The framebuffer window size, or zero when no framebuffer was mapped.
pub fn framebuffer_size() -> u64 {
    FB_MAPPED.load(Ordering::Acquire)
}

/// Virtual address of the framebuffer's first pixel, or zero when unmapped.
///
/// Limine's physical framebuffer need not start on a page boundary. The mapping
/// begins at [`FB_BASE`]; this accessor adds the offset that was present before
/// the first mapped page.
pub fn framebuffer_base() -> u64 {
    if FB_MAPPED.load(Ordering::Acquire) == 0 {
        return 0;
    }
    FB_BASE + FB_OFFSET.load(Ordering::Acquire)
}

/// Allocate a fresh PML4 whose upper half shares the kernel's.
///
/// Used by address spaces. The kernel half entries are copied; the lower half
/// starts empty. The caller owns the returned table and must eventually call
/// `free_tables`.
#[allow(dead_code)] // used by the address-space work in MG 3.4
pub fn fork_kernel_half() -> Option<PageTable<KernelFrames>> {
    let root = frame::alloc_frame()?;
    let mut frames = KernelFrames;
    {
        let guard = TABLES.lock();
        let master = guard.as_ref()?;
        for index in 256..512 {
            let entry = frames.read(master.root(), index);
            if entry != 0 {
                frames.write(root, index, entry);
            }
        }
    }
    Some(PageTable::new(root, frames))
}

fn configure_pat() {
    if !cpu::cpuid(1, 0).edx_bit(16) {
        warn!(target: "paging", "PAT is not supported; cache attributes use PWT/PCD only");
        return;
    }
    cpu::write_pat(PAT_VALUE);
    let readback = cpu::read_pat();
    if readback != PAT_VALUE {
        warn!(
            target: "paging",
            "PAT readback mismatch: {:#x} != {:#x}",
            readback,
            PAT_VALUE
        );
    } else {
        info!(target: "paging", "PAT configured: WB/WT/UC-/UC/WC");
    }
}

/// Return the live `IA32_PAT` value for the regression gate.
#[cfg(feature = "qtest-pat")]
pub fn pat_value() -> u64 {
    cpu::read_pat()
}

/// The `IA32_PAT` value the kernel programs.
#[cfg(feature = "qtest-pat")]
pub const PAT_EXPECTED: u64 = PAT_VALUE;

fn map_kernel(
    table: &mut PageTable<KernelFrames>,
    executable_physical: u64,
    executable_virtual: u64,
) -> Option<()> {
    // SAFETY: these are linker-defined symbols; taking their address is always
    // valid and they mark section boundaries in the kernel image.
    let (text_start, rodata_start, data_start, bss_start, kernel_end) = unsafe {
        (
            &__text_start as *const u8 as u64,
            &__rodata_start as *const u8 as u64,
            &__data_start as *const u8 as u64,
            &__bss_start as *const u8 as u64,
            &__kernel_end as *const u8 as u64,
        )
    };
    if text_start != executable_virtual {
        warn!(
            target: "paging",
            "kernel text {:#x} != executable base {:#x}",
            text_start,
            executable_virtual,
        );
    }
    if text_start < KERNEL_BASE {
        warn!(
            target: "kaslr",
            "kernel base {:#x} is below the higher-half window",
            text_start
        );
    }
    // Printing the kernel base in a production build would undo part of what
    // KASLR is for. Debug builds (and the dedicated qtest build) are the only
    // ones that disclose it.
    #[cfg(debug_assertions)]
    info!(
        target: "kaslr",
        "kernel base {:#x} (slide {:#x} from {:#x})",
        text_start,
        text_start.wrapping_sub(KERNEL_BASE),
        KERNEL_BASE,
    );
    #[cfg(debug_assertions)]
    info!(
        target: "paging",
        "exec phys {:#x} virt {:#x}; text {:#x}-{:#x} rodata {:#x} data {:#x} end {:#x}",
        executable_physical,
        executable_virtual,
        text_start,
        rodata_start,
        rodata_start,
        data_start,
        kernel_end
    );
    if map_section(
        table,
        executable_physical,
        executable_virtual,
        text_start,
        rodata_start,
        Permissions::kernel_code(),
    )
    .is_none()
    {
        warn!(target: "paging", "text map failed");
        return None;
    }
    if map_section(
        table,
        executable_physical,
        executable_virtual,
        rodata_start,
        data_start,
        Permissions::kernel_read_only(),
    )
    .is_none()
    {
        warn!(target: "paging", "rodata map failed");
        return None;
    }
    let end = align_up(kernel_end, PAGE_SIZE)?;
    if map_section(
        table,
        executable_physical,
        executable_virtual,
        data_start,
        end,
        Permissions::kernel_data(),
    )
    .is_none()
    {
        warn!(target: "paging", "data map failed");
        return None;
    }
    #[cfg(debug_assertions)]
    info!(
        target: "paging",
        "kernel sections: text {:#x}-{:#x} RX, rodata {:#x}-{:#x} R+NX, data/bss {:#x}-{:#x} RW+NX",
        text_start,
        rodata_start,
        rodata_start,
        data_start,
        data_start,
        end,
    );
    #[cfg(not(debug_assertions))]
    info!(
        target: "paging",
        "kernel image: {} KiB text, {} KiB rodata, {} KiB data/bss",
        (rodata_start - text_start) / 1024,
        (data_start - rodata_start) / 1024,
        (end - data_start) / 1024,
    );
    let _ = bss_start;
    Some(())
}

fn map_section(
    table: &mut PageTable<KernelFrames>,
    executable_physical: u64,
    executable_virtual: u64,
    start: u64,
    end: u64,
    permissions: Permissions,
) -> Option<()> {
    if end <= start {
        return Some(());
    }
    let pages = ((end - start).div_ceil(PAGE_SIZE)) as usize;
    let physical = executable_physical.checked_add(start.checked_sub(executable_virtual)?)?;
    let virtual_address = VirtAddr::try_new(start)?;
    table
        .map_range(virtual_address, PhysAddr::new(physical), pages, permissions)
        .ok()?;
    Some(())
}

/// Make the HHDM alias of the kernel image read-only and non-executable.
///
/// The direct map is RW+NX for ordinary memory. Mapping kernel `.text` writable
/// through the HHDM would create a writable alias of executable code, which
/// defeats W^X even though no single PTE is W+X. Splitting the alias and
/// clearing write permission closes that hole.
fn protect_kernel_hhdm_alias(
    table: &mut PageTable<KernelFrames>,
    hhdm: centaur_mm::Hhdm,
    executable_physical: u64,
    executable_virtual: u64,
) -> Option<()> {
    // SAFETY: linker symbol address, as in `map_kernel`.
    let kernel_end = unsafe { &__kernel_end as *const u8 as u64 };
    let size = kernel_end.checked_sub(executable_virtual)?;
    let start = hhdm.phys_to_virt(PhysAddr::new(executable_physical))?;
    let pages = size.div_ceil(PAGE_SIZE);
    for page in 0..pages {
        let virtual_address = start.checked_add(page * PAGE_SIZE)?;
        table
            .protect(virtual_address, Permissions::kernel_read_only())
            .ok()?;
    }
    info!(
        target: "paging",
        "HHDM kernel alias {:#x}-{:#x} is R+NX ({} pages)",
        start.get(),
        start.get() + size,
        pages,
    );
    Some(())
}

fn map_framebuffer(table: &mut PageTable<KernelFrames>, framebuffer: FramebufferMap) -> Option<()> {
    if framebuffer.size == 0 {
        return Some(());
    }
    let base = framebuffer.physical & !(PAGE_SIZE - 1);
    let offset = framebuffer.physical - base;
    let size = offset.checked_add(framebuffer.size)?;
    let pages = (size.div_ceil(PAGE_SIZE)) as usize;
    table
        .map_range(
            VirtAddr::try_new(FB_BASE)?,
            PhysAddr::new(base),
            pages,
            Permissions::framebuffer(),
        )
        .ok()?;
    FB_MAPPED.store(pages as u64 * PAGE_SIZE, Ordering::Release);
    FB_OFFSET.store(offset, Ordering::Release);
    info!(
        target: "paging",
        "framebuffer {:#x}-{:#x} -> {:#x} (WC, NX, {} pages)",
        framebuffer.physical,
        framebuffer.physical + framebuffer.size,
        FB_BASE,
        pages,
    );
    Some(())
}

fn align_up(value: u64, align: u64) -> Option<u64> {
    value
        .checked_add(align - 1)
        .map(|value| value & !(align - 1))
}

/// Read an entry from an arbitrary table, for diagnostics and address spaces.
#[allow(dead_code)] // used by the address-space work in MG 3.4
pub fn read_entry(table: PhysAddr, index: usize) -> Entry {
    Entry::from_raw(KernelFrames.read(table, index))
}

/// A byte that must always live in `.rodata`, used by the write-protection
/// self-test.
#[cfg(feature = "qtest-ro-page")]
#[used]
#[link_section = ".rodata"]
static RO_PROBE: u8 = 0x5A;

/// Address of the read-only probe, or zero before the test starts.
#[cfg(feature = "qtest-ro-page")]
static RO_PROBE_ADDR: AtomicU64 = AtomicU64::new(0);

/// Address of [`RO_PROBE`].
#[cfg(feature = "qtest-ro-page")]
pub fn ro_probe_address() -> u64 {
    &RO_PROBE as *const u8 as u64
}

/// Arm the read-only probe and try to write one byte to it.
///
/// Returns only if the write unexpectedly succeeded.
#[cfg(feature = "qtest-ro-page")]
pub fn probe_readonly_write() -> bool {
    let address = ro_probe_address();
    RO_PROBE_ADDR.store(address, Ordering::Release);
    // SAFETY: the instruction intentionally writes to a read-only page; the
    // #PF handler recognises `address` and reports the error code. If the page
    // is writable this is an ordinary store to a static.
    unsafe {
        core::arch::asm!("mov byte ptr [{}], 1", in(reg) address, options(nostack));
    }
    true
}

/// Whether `address` is the armed read-only probe.
#[cfg(feature = "qtest-ro-page")]
pub fn is_ro_probe(address: u64) -> bool {
    let probe = RO_PROBE_ADDR.load(Ordering::Acquire);
    probe != 0 && probe == address
}

/// A scratch virtual slot for the page-API self-test.
#[cfg(feature = "selftest")]
const SCRATCH_BASE: u64 = 0xffff_a000_0000_0000;

/// Exercise map, map_range, translate, protect, and unmap on live tables.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let mut passed = true;
    if let Some(frame) = frame::alloc_frame() {
        let Some(virtual_address) = VirtAddr::try_new(SCRATCH_BASE) else {
            return false;
        };
        passed &= map(virtual_address, frame, Permissions::kernel_data()).is_ok();
        passed &= translate(virtual_address)
            .map(|translation| translation.physical == frame)
            .unwrap_or(false);
        passed &= protect(virtual_address, Permissions::kernel_read_only()).is_ok();
        passed &= translate(virtual_address)
            .map(|translation| !translation.entry.is_writable())
            .unwrap_or(false);
        passed &= unmap(virtual_address)
            .map(|removed| removed.physical == frame)
            .unwrap_or(false);
        let _ = frame::free_frame(frame);
    } else {
        passed = false;
    }

    if let Some(base) = frame::alloc_contiguous(2, PAGE_SIZE, false) {
        let Some(virtual_address) = VirtAddr::try_new(SCRATCH_BASE + PAGE_SIZE * 8) else {
            return false;
        };
        passed &= map_range(virtual_address, base, 2, Permissions::kernel_data()).is_ok();
        passed &= translate(virtual_address)
            .map(|translation| translation.physical == base)
            .unwrap_or(false);
        passed &= unmap(virtual_address).is_ok();
        if let Some(second) = virtual_address.checked_add(PAGE_SIZE) {
            passed &= unmap(second).is_ok();
        }
        let _ = frame::free_frame(base);
        if let Some(second) = base.checked_add(PAGE_SIZE) {
            let _ = frame::free_frame(second);
        }
    } else {
        passed = false;
    }

    if passed {
        crate::kqtest!("QTEST: page api ok root={:#x}", root().get());
    }
    passed
}
