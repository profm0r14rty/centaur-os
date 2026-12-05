//! Physical frame management.
//!
//! Limine's memory map is copied into a [`BitmapAllocator`] once, before any
//! other kernel subsystem needs memory. Every frame that is handed out is zeroed
//! through the higher-half direct map, so callers never observe firmware or
//! previous-kernel data.
//!
//! # Bootloader reclaimable memory
//!
//! Limine labels its own code, data, and page tables `BOOTLOADER_RECLAIMABLE`.
//! Those frames are **not** made available at initialisation: the kernel is
//! still executing on Limine's page tables and, on some boot paths, on a stack
//! that lives in that memory. The reclamation condition is therefore explicit:
//!
//! 1. the kernel has switched to its own page tables (`CR3` is ours);
//! 2. the kernel is running on a stack allocated from the frame allocator;
//! 3. every Limine response has been copied or consumed (memory map, HHDM,
//!    framebuffer geometry and physical address, RSDP-derived ACPI data);
//! 4. no pointer into bootloader memory remains live.
//!
//! Only then does [`reclaim_bootloader`] run. It is called once, late in boot,
//! and is a no-op on a second call. The old bootloader stack and page tables are
//! deliberately abandoned rather than unwound; nothing returns to `_start`.

use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_mm::bitmap::InitError;
use centaur_mm::{AllocError, BitmapAllocator, FreeError, Hhdm, MemoryRegion, PhysAddr};
use limine::request::MemmapResponse;

/// Words in the frame bitmap. 32768 words cover 8 GiB of 4 KiB frames.
const BITMAP_WORDS: usize = 32768;
/// Maximum regions copied from one Limine memory-map type.
const MAX_REGIONS: usize = 128;

/// The global frame allocator.
static FRAMES: IrqSpinLock<BitmapAllocator<BITMAP_WORDS>> =
    IrqSpinLock::new(BitmapAllocator::new());

/// Direct-map offset, or zero before [`init`].
static HHDM_OFFSET: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Initialise the allocator from Limine's memory map.
///
/// Returns the initial accounting. `hhdm` is the direct-map offset; without it
/// the allocator can still be queried but cannot hand out zeroed frames.
pub fn init(memmap: &MemmapResponse, hhdm: u64) -> Result<centaur_mm::Stats, InitError> {
    use limine::memmap::{MEMMAP_BOOTLOADER_RECLAIMABLE, MEMMAP_USABLE};

    let mut usable = [MemoryRegion::new(0, 0); MAX_REGIONS];
    let mut reclaimable = [MemoryRegion::new(0, 0); MAX_REGIONS];
    let mut usable_count = 0;
    let mut reclaimable_count = 0;

    for entry in memmap.entries() {
        if entry.length == 0 {
            continue;
        }
        let region = MemoryRegion::new(entry.base, entry.length);
        match entry.type_ {
            MEMMAP_USABLE if usable_count < MAX_REGIONS => {
                usable[usable_count] = region;
                usable_count += 1;
            }
            MEMMAP_BOOTLOADER_RECLAIMABLE if reclaimable_count < MAX_REGIONS => {
                reclaimable[reclaimable_count] = region;
                reclaimable_count += 1;
            }
            _ => {}
        }
    }

    let stats = {
        let mut allocator = FRAMES.lock();
        allocator.init(&usable[..usable_count], &reclaimable[..reclaimable_count])?;
        allocator.stats()
    };
    HHDM_OFFSET.store(hhdm, core::sync::atomic::Ordering::Release);
    info!(
        target: "mm",
        "frames: total {} MiB, usable {} MiB ({} frames), reclaimable {} MiB, reserved {} MiB",
        frames_to_mib(stats.total_frames),
        frames_to_mib(stats.usable_frames),
        stats.usable_frames,
        frames_to_mib(stats.reclaimable_frames),
        frames_to_mib(stats.reserved_frames()),
    );
    Ok(stats)
}

/// Reserve physical page zero if it is still free.
///
/// Some DMA engines treat address zero as "no buffer". The frame allocator's
/// self-test deliberately exercises the first frame, so this runs immediately
/// afterwards, before any device or page table allocates memory.
pub fn reserve_low_frame() {
    let frame = PhysAddr::new(0);
    if FRAMES.lock().reserve(frame).is_ok() {
        info!(target: "mm", "reserved low frame {:#x}", frame.get());
    }
}

/// Return current allocator accounting.
pub fn stats() -> centaur_mm::Stats {
    FRAMES.lock().stats()
}

/// The direct-map handle, if one was supplied.
pub fn hhdm() -> Option<Hhdm> {
    Hhdm::new(HHDM_OFFSET.load(core::sync::atomic::Ordering::Acquire))
}

/// Translate a physical address through the direct map.
pub fn phys_to_virt(physical: PhysAddr) -> Option<centaur_mm::VirtAddr> {
    hhdm()?.phys_to_virt(physical)
}

/// Allocate one zeroed frame.
pub fn alloc_frame() -> Option<PhysAddr> {
    let hhdm = hhdm()?;
    let frame = FRAMES
        .lock()
        .alloc_frame_zeroed(|frame| zero_frame(hhdm, frame))
        .ok()?;
    Some(frame)
}

/// Allocate `count` physically contiguous, zeroed frames.
pub fn alloc_contiguous(count: usize, align: u64, below_4g: bool) -> Option<PhysAddr> {
    let hhdm = hhdm()?;
    let mut frames = FRAMES.lock();
    let base = frames
        .alloc_contiguous(count, align, below_4g)
        .map_err(|_| AllocError::OutOfMemory)
        .ok()?;
    for index in 0..count as u64 {
        let frame = base.checked_add(index * centaur_mm::PAGE_SIZE)?;
        zero_frame(hhdm, frame);
    }
    Some(base)
}

/// Return a frame to the allocator after zeroing it.
///
/// Zero-on-free complements zero-on-alloc: a frame never contains data from a
/// previous owner once it is free, so an allocator bug that hands out an
/// unzeroed frame cannot leak kernel or user contents. The scrub runs while the
/// allocator lock is held (`free_with`), which prevents a concurrent allocation
/// from observing the frame mid-erase.
pub fn free_frame(frame: PhysAddr) -> Result<(), FreeError> {
    let Some(hhdm) = hhdm() else {
        return FRAMES.lock().free(frame);
    };
    FRAMES
        .lock()
        .free_with(frame, |frame| zero_frame(hhdm, frame))
}

/// Zero a physical frame through the direct map.
///
/// This is also used by the page-table code, which needs a known-zero table
/// page before filling entries.
pub fn zero_frame(hhdm: Hhdm, frame: PhysAddr) {
    let Some(virtual_address) = hhdm.phys_to_virt(frame) else {
        warn!(target: "mm", "cannot zero frame {:#x}: outside the direct map", frame.get());
        return;
    };
    // SAFETY: the direct map covers the frame for at least 4 KiB and the frame
    // allocator guarantees exclusive ownership while it is allocated.
    unsafe {
        core::ptr::write_bytes(
            virtual_address.get() as *mut u8,
            0,
            centaur_mm::PAGE_SIZE as usize,
        );
    }
}

/// Release bootloader-reclaimable memory.
///
/// Call only after the conditions in the module documentation are met. Returns
/// the number of frames that became available.
#[allow(dead_code)] // called after the page-table and stack switch in MG 3.2
pub fn reclaim_bootloader() -> usize {
    let released = FRAMES.lock().reclaim_bootloader_regions();
    if released > 0 {
        let stats = stats();
        info!(
            target: "mm",
            "reclaimed {} bootloader frames ({} MiB); usable now {} MiB",
            released,
            frames_to_mib(released as u64),
            frames_to_mib(stats.usable_frames),
        );
    }
    released
}

/// Convert a frame count into MiB for log output.
pub const fn frames_to_mib(frames: u64) -> u64 {
    frames * centaur_mm::PAGE_SIZE / (1024 * 1024)
}

/// Exercise allocation, zeroing, contiguous allocation, and double-free
/// detection. Returns `true` when every check passed.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let Some(frame) = alloc_frame() else {
        return false;
    };
    let Some(virtual_address) = phys_to_virt(frame) else {
        return false;
    };
    // SAFETY: the frame is allocated for the duration of this function, the
    // direct map covers it, and the allocator zeroed it before returning.
    let zeroed = unsafe { core::ptr::read_volatile(virtual_address.get() as *const u64) } == 0;
    let freed = free_frame(frame).is_ok();
    let double_free = free_frame(frame) == Err(FreeError::DoubleFree);

    let mut contiguous_ok = false;
    if let Some(base) = alloc_contiguous(2, 8 * centaur_mm::PAGE_SIZE, true) {
        contiguous_ok = base.is_aligned_to(8 * centaur_mm::PAGE_SIZE)
            && free_frame(base).is_ok()
            && base
                .checked_add(centaur_mm::PAGE_SIZE)
                .is_some_and(|second| free_frame(second).is_ok());
    }

    let passed = zeroed && freed && double_free && contiguous_ok;
    if passed {
        crate::kqtest!(
            "QTEST: frame allocator ok frame={:#x} contiguous={}",
            frame.get(),
            contiguous_ok,
        );
    } else {
        crate::kqtest!(
            "QTEST: frame allocator self-test failed zeroed={} freed={} double_free={} contiguous={} frame={:#x}",
            zeroed,
            freed,
            double_free,
            contiguous_ok,
            frame.get(),
        );
    }
    passed
}
