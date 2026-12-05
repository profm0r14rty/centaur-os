//! A bitmap physical-frame allocator.
//!
//! One bit represents one 4 KiB frame. A set bit means the frame is in use
//! (either reserved by firmware or currently allocated); a clear bit means the
//! frame is free. The usable regions are recorded separately so an invalid or
//! double free can be classified without a second bitmap.
//!
//! The allocator owns its bitmap in a fixed-size array so it can live in the
//! kernel's BSS without an allocator. `WORDS` bounds how much physical address
//! space is managed: `WORDS * 64 * 4096` bytes. The kernel uses 32768 words,
//! which covers 8 GiB.
//!
//! Zeroing is performed by the caller through [`BitmapAllocator::alloc_frame_zeroed`].
//! The core itself never dereferences physical memory, which is what makes it
//! testable on the host.

use crate::addr::{PhysAddr, PAGE_SHIFT, PAGE_SIZE};

/// Maximum number of usable regions recorded.
pub const MAX_REGIONS: usize = 128;

/// A page-aligned physical memory region.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryRegion {
    /// First physical byte of the region.
    pub base: PhysAddr,
    /// Length in bytes.
    pub len: u64,
}

impl MemoryRegion {
    /// Build a region from a base address and length.
    pub const fn new(base: u64, len: u64) -> Self {
        Self {
            base: PhysAddr::new(base),
            len,
        }
    }

    /// Exclusive end address, or `None` on overflow.
    pub const fn end(self) -> Option<PhysAddr> {
        self.base.checked_add(self.len)
    }

    /// Number of whole 4 KiB frames in the region.
    pub const fn frames(self) -> u64 {
        self.len >> PAGE_SHIFT
    }
}

/// Why the allocator could not be initialised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// More usable or reclaimable regions than [`MAX_REGIONS`].
    TooManyRegions,
    /// No page-aligned usable memory was supplied.
    NoUsableMemory,
    /// The physical address space does not fit in the configured bitmap.
    BitmapTooSmall,
    /// A region's end address overflowed a 52-bit physical address.
    AddressOverflow,
}

/// Why a free request was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreeError {
    /// The address was not 4 KiB aligned.
    Unaligned,
    /// The address is outside the managed physical range.
    OutOfRange,
    /// The frame is not part of any usable region.
    NotUsable,
    /// The frame is usable but already free.
    DoubleFree,
}

/// Why an allocation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocError {
    /// No suitable free frame or run of frames exists.
    OutOfMemory,
    /// `alloc_contiguous` was called with zero frames or a bad alignment.
    InvalidRequest,
}

/// A snapshot of allocator accounting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Highest managed frame number.
    pub total_frames: u64,
    /// Frames in usable regions.
    pub usable_frames: u64,
    /// Frames currently handed out.
    pub allocated_frames: u64,
    /// Usable frames not handed out.
    pub free_frames: u64,
    /// Frames in bootloader-reclaimable regions that are not yet reclaimed.
    pub reclaimable_frames: u64,
}

impl Stats {
    /// Bytes in usable regions.
    pub const fn usable_bytes(&self) -> u64 {
        self.usable_frames << PAGE_SHIFT
    }

    /// Bytes currently allocated.
    pub const fn allocated_bytes(&self) -> u64 {
        self.allocated_frames << PAGE_SHIFT
    }

    /// Frames that are neither usable nor reclaimable (firmware reserved).
    pub const fn reserved_frames(&self) -> u64 {
        self.total_frames
            .saturating_sub(self.usable_frames)
            .saturating_sub(self.reclaimable_frames)
    }
}

/// A bitmap frame allocator over at most `WORDS * 64` frames.
pub struct BitmapAllocator<const WORDS: usize> {
    bits: [u64; WORDS],
    frame_count: u64,
    usable_frames: u64,
    allocated_frames: u64,
    reclaimable_frames: u64,
    cursor: u64,
    regions: [MemoryRegion; MAX_REGIONS],
    region_count: usize,
    reclaimable: [MemoryRegion; MAX_REGIONS],
    reclaimable_count: usize,
    reclaimed: bool,
}

impl<const WORDS: usize> BitmapAllocator<WORDS> {
    /// Create an allocator with every frame marked reserved.
    pub const fn new() -> Self {
        Self {
            bits: [u64::MAX; WORDS],
            frame_count: 0,
            usable_frames: 0,
            allocated_frames: 0,
            reclaimable_frames: 0,
            cursor: 0,
            regions: [MemoryRegion::new(0, 0); MAX_REGIONS],
            region_count: 0,
            reclaimable: [MemoryRegion::new(0, 0); MAX_REGIONS],
            reclaimable_count: 0,
            reclaimed: false,
        }
    }

    /// Reset the allocator and mark the supplied regions usable.
    ///
    /// Bases are rounded up and ends down to whole frames. Reclaimable regions
    /// are recorded but kept reserved until
    /// [`BitmapAllocator::reclaim_bootloader_regions`] is called.
    pub fn init(
        &mut self,
        usable: &[MemoryRegion],
        reclaimable: &[MemoryRegion],
    ) -> Result<(), InitError> {
        if usable.len() > MAX_REGIONS || reclaimable.len() > MAX_REGIONS {
            return Err(InitError::TooManyRegions);
        }
        self.bits = [u64::MAX; WORDS];
        self.usable_frames = 0;
        self.allocated_frames = 0;
        self.reclaimable_frames = 0;
        self.cursor = 0;
        self.region_count = 0;
        self.reclaimable_count = 0;
        self.reclaimed = false;

        let mut max_end = 0u64;
        for region in usable {
            let Some(normalised) = normalise(*region)? else {
                continue;
            };
            if self.region_count >= MAX_REGIONS {
                return Err(InitError::TooManyRegions);
            }
            self.regions[self.region_count] = normalised;
            self.region_count += 1;
            max_end = max_end.max(normalised.end().ok_or(InitError::AddressOverflow)?.get());
            self.usable_frames += normalised.frames();
        }
        for region in reclaimable {
            let Some(normalised) = normalise(*region)? else {
                continue;
            };
            if self.reclaimable_count >= MAX_REGIONS {
                return Err(InitError::TooManyRegions);
            }
            self.reclaimable[self.reclaimable_count] = normalised;
            self.reclaimable_count += 1;
            max_end = max_end.max(normalised.end().ok_or(InitError::AddressOverflow)?.get());
            self.reclaimable_frames += normalised.frames();
        }
        if self.usable_frames == 0 {
            return Err(InitError::NoUsableMemory);
        }

        self.frame_count = max_end.div_ceil(PAGE_SIZE);
        if self.frame_count > (WORDS as u64) * 64 {
            return Err(InitError::BitmapTooSmall);
        }

        for index in 0..self.region_count {
            let region = self.regions[index];
            self.clear_range(region.base.frame_number(), region.frames());
        }
        Ok(())
    }

    /// Permanently reserve one usable frame.
    ///
    /// Used for the physical null page, which some DMA engines treat as "no
    /// buffer". Reserving an already allocated or unusable frame is an error;
    /// reserving twice is idempotent.
    pub fn reserve(&mut self, frame: PhysAddr) -> Result<(), AllocError> {
        if !frame.is_aligned_to(PAGE_SIZE) {
            return Err(AllocError::InvalidRequest);
        }
        let index = frame.frame_number();
        if index >= self.frame_count || !self.is_usable(index) {
            return Err(AllocError::InvalidRequest);
        }
        if !self.is_used(index) {
            self.set_used(index);
            self.allocated_frames += 1;
        }
        Ok(())
    }

    /// Return allocator accounting.
    pub const fn stats(&self) -> Stats {
        Stats {
            total_frames: self.frame_count,
            usable_frames: self.usable_frames,
            allocated_frames: self.allocated_frames,
            free_frames: self.usable_frames - self.allocated_frames,
            reclaimable_frames: self.reclaimable_frames,
        }
    }

    /// Allocate one zeroed 4 KiB frame.
    ///
    /// `zero` is invoked exactly once, after the frame is marked allocated, so a
    /// callback that writes through the direct map cannot race another
    /// allocation of the same frame.
    pub fn alloc_frame_zeroed<F: FnOnce(PhysAddr)>(
        &mut self,
        zero: F,
    ) -> Result<PhysAddr, AllocError> {
        let frame = self.alloc_frame()?;
        zero(frame);
        Ok(frame)
    }

    /// Allocate one 4 KiB frame.
    pub fn alloc_frame(&mut self) -> Result<PhysAddr, AllocError> {
        if self.usable_frames == self.allocated_frames {
            return Err(AllocError::OutOfMemory);
        }
        let start = self.cursor;
        if let Some(index) = self.find_free(start).or_else(|| self.find_free(0)) {
            self.set_used(index);
            self.allocated_frames += 1;
            self.cursor = (index + 1) % self.frame_count.max(1);
            return PhysAddr::from_frame(index).ok_or(AllocError::OutOfMemory);
        }
        Err(AllocError::OutOfMemory)
    }

    /// Allocate `count` physically contiguous frames.
    ///
    /// `align` is the byte alignment of the first frame; it must be a power of
    /// two of at least [`PAGE_SIZE`] (zero is treated as [`PAGE_SIZE`]). When
    /// `below_4g` is set the run must start below the 4 GiB boundary.
    pub fn alloc_contiguous(
        &mut self,
        count: usize,
        align: u64,
        below_4g: bool,
    ) -> Result<PhysAddr, AllocError> {
        if count == 0 {
            return Err(AllocError::InvalidRequest);
        }
        let align = if align == 0 { PAGE_SIZE } else { align };
        if !align.is_power_of_two() || align < PAGE_SIZE {
            return Err(AllocError::InvalidRequest);
        }
        let count = count as u64;
        let align_frames = align >> PAGE_SHIFT;
        let limit = if below_4g {
            self.frame_count.min(1 << (32 - PAGE_SHIFT))
        } else {
            self.frame_count
        };
        if count > limit {
            return Err(AllocError::OutOfMemory);
        }

        let mut candidate = 0u64;
        while candidate < limit {
            candidate = candidate.div_ceil(align_frames) * align_frames;
            if candidate >= limit {
                break;
            }
            let Some(start) = self.find_free(candidate) else {
                break;
            };
            // `find_free` returns the first free frame at or after `candidate`;
            // it is not necessarily aligned. Round the run start up so the
            // returned address honours the documented `align` contract.
            let start = start.div_ceil(align_frames) * align_frames;
            if start >= limit {
                break;
            }
            let mut run = 0u64;
            while run < count && start + run < limit && !self.is_used(start + run) {
                run += 1;
            }
            if run == count {
                for index in start..start + count {
                    self.set_used(index);
                }
                self.allocated_frames += count;
                self.cursor = (start + count) % self.frame_count.max(1);
                return PhysAddr::from_frame(start).ok_or(AllocError::OutOfMemory);
            }
            candidate = start + 1;
        }
        Err(AllocError::OutOfMemory)
    }

    /// Return one frame to the allocator.
    ///
    /// The classification distinguishes an unaligned address, an address
    /// outside the map, a reserved frame, and a genuine double free.
    pub fn free(&mut self, frame: PhysAddr) -> Result<(), FreeError> {
        self.free_with(frame, |_| {})
    }

    /// Return one frame after running `scrub` while the allocator still owns it.
    ///
    /// The kernel uses this to zero a frame before it becomes allocatable
    /// again. Running the callback under the allocator lock is what makes the
    /// operation race-free: a concurrent allocation cannot observe the frame
    /// between the ownership check and the scrub.
    pub fn free_with<F>(&mut self, frame: PhysAddr, scrub: F) -> Result<(), FreeError>
    where
        F: FnOnce(PhysAddr),
    {
        if !frame.is_aligned_to(PAGE_SIZE) {
            return Err(FreeError::Unaligned);
        }
        let index = frame.frame_number();
        if index >= self.frame_count {
            return Err(FreeError::OutOfRange);
        }
        if !self.is_usable(index) {
            return Err(FreeError::NotUsable);
        }
        if !self.is_used(index) {
            return Err(FreeError::DoubleFree);
        }
        scrub(frame);
        self.set_free(index);
        self.allocated_frames -= 1;
        Ok(())
    }

    /// Release the recorded bootloader-reclaimable regions.
    ///
    /// Returns the number of frames that became free. Calling this twice is a
    /// no-op: the second call returns zero rather than corrupting the
    /// accounting. The caller is responsible for the safety condition described
    /// in the kernel's `mm::frame` documentation: every bootloader structure and
    /// stack must already be abandoned.
    pub fn reclaim_bootloader_regions(&mut self) -> usize {
        if self.reclaimed {
            return 0;
        }
        self.reclaimed = true;
        if self.region_count + self.reclaimable_count > MAX_REGIONS {
            // Without room to record the newly usable regions the allocator
            // cannot classify frees correctly, so leave them reserved.
            return 0;
        }
        let mut released = 0usize;
        for copy in 0..self.reclaimable_count {
            let region = self.reclaimable[copy];
            self.regions[self.region_count] = region;
            self.region_count += 1;
            let start = region.base.frame_number();
            for index in start..start + region.frames() {
                if self.is_used(index) {
                    self.set_free(index);
                    self.usable_frames += 1;
                    self.reclaimable_frames -= 1;
                    released += 1;
                }
            }
        }
        self.reclaimable_count = 0;
        released
    }

    /// Return `true` when `frame` belongs to a usable region.
    pub fn is_usable_frame(&self, frame: PhysAddr) -> bool {
        frame.is_aligned_to(PAGE_SIZE) && self.is_usable(frame.frame_number())
    }

    fn is_usable(&self, index: u64) -> bool {
        self.regions[..self.region_count]
            .iter()
            .any(|region| index >= region.base.frame_number() && index < region.end_frame())
    }

    fn find_free(&self, start: u64) -> Option<u64> {
        if start >= self.frame_count {
            return None;
        }
        let mut word_index = (start / 64) as usize;
        while word_index < WORDS {
            let word_start = word_index as u64 * 64;
            if word_start >= self.frame_count {
                break;
            }
            // Invert so a set bit means "free"; bits past `frame_count` are
            // permanently used and therefore never appear here.
            let free = !self.bits[word_index];
            let masked = if word_start < start {
                free & (!0u64 << (start - word_start))
            } else {
                free
            };
            if masked != 0 {
                return Some(word_start + masked.trailing_zeros() as u64);
            }
            word_index += 1;
        }
        None
    }

    fn is_used(&self, index: u64) -> bool {
        let word = (index / 64) as usize;
        self.bits[word] & (1 << (index % 64)) != 0
    }

    fn set_used(&mut self, index: u64) {
        self.bits[(index / 64) as usize] |= 1 << (index % 64);
    }

    fn set_free(&mut self, index: u64) {
        self.bits[(index / 64) as usize] &= !(1 << (index % 64));
    }

    fn clear_range(&mut self, start: u64, count: u64) {
        for index in start..start + count {
            self.set_free(index);
        }
    }
}

impl<const WORDS: usize> Default for BitmapAllocator<WORDS> {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryRegion {
    /// Exclusive end frame, assuming the region was normalised.
    const fn end_frame(self) -> u64 {
        if self.len == 0 {
            return 0;
        }
        self.base.frame_number() + self.frames()
    }
}

/// Round a region to whole frames, returning `None` for an empty region.
fn normalise(region: MemoryRegion) -> Result<Option<MemoryRegion>, InitError> {
    let end = region.end().ok_or(InitError::AddressOverflow)?;
    let start = match region.base.align_up(PAGE_SIZE) {
        Some(start) => start,
        None => return Err(InitError::AddressOverflow),
    };
    let end = end.align_down(PAGE_SIZE);
    if end.get() <= start.get() {
        return Ok(None);
    }
    Ok(Some(MemoryRegion {
        base: start,
        len: end.get() - start.get(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashSet;

    const SMALL: usize = 8; // 512 frames = 2 MiB

    fn allocator() -> BitmapAllocator<SMALL> {
        let mut allocator = BitmapAllocator::new();
        allocator
            .init(
                &[
                    MemoryRegion::new(0, 64 * PAGE_SIZE),
                    MemoryRegion::new(128 * PAGE_SIZE, 64 * PAGE_SIZE),
                ],
                &[],
            )
            .unwrap();
        allocator
    }

    #[test]
    fn init_rounds_regions_and_accounts_frames() {
        let mut allocator = BitmapAllocator::<16>::new();
        allocator
            .init(
                &[MemoryRegion::new(0x1001, 0x2FFF)],
                &[MemoryRegion::new(0x8000, 0x2000)],
            )
            .unwrap();
        let stats = allocator.stats();
        assert_eq!(stats.total_frames, 10);
        assert_eq!(stats.usable_frames, 2); // 0x2000..0x4000
        assert_eq!(stats.reclaimable_frames, 2);
        assert_eq!(stats.free_frames, 2);
        assert_eq!(stats.reserved_frames(), 6);
    }

    #[test]
    fn a_reserved_frame_is_never_allocated() {
        let mut allocator = allocator();
        allocator
            .reserve(PhysAddr::new(0))
            .expect("reserve frame zero");
        for _ in 0..127 {
            let frame = allocator.alloc_frame().expect("frame");
            assert_ne!(frame.get(), 0);
        }
        assert_eq!(allocator.reserve(PhysAddr::new(0)), Ok(()));
    }

    #[test]
    fn allocates_every_frame_then_reports_oom() {
        let mut allocator = allocator();
        let mut seen = HashSet::new();
        for _ in 0..128 {
            let frame = allocator.alloc_frame().unwrap();
            assert!(seen.insert(frame), "frame {frame:?} handed out twice");
        }
        assert_eq!(allocator.alloc_frame(), Err(AllocError::OutOfMemory));
        assert_eq!(allocator.stats().free_frames, 0);
    }

    #[test]
    fn classifies_bad_frees() {
        let mut allocator = allocator();
        let frame = allocator.alloc_frame().unwrap();
        assert_eq!(allocator.free(frame), Ok(()));
        assert_eq!(allocator.free(frame), Err(FreeError::DoubleFree));
        assert_eq!(
            allocator.free(PhysAddr::new(frame.get() + 1)),
            Err(FreeError::Unaligned)
        );
        assert_eq!(
            allocator.free(PhysAddr::new(0x10_0000)),
            Err(FreeError::OutOfRange)
        );
        assert_eq!(
            allocator.free(PhysAddr::new(64 * PAGE_SIZE)),
            Err(FreeError::NotUsable)
        );
    }

    #[test]
    fn scrub_runs_only_for_an_owned_frame() {
        let mut allocator = allocator();
        let frame = allocator.alloc_frame().unwrap();
        let mut scrubbed = None;
        assert_eq!(
            allocator.free_with(frame, |freed| scrubbed = Some(freed)),
            Ok(())
        );
        assert_eq!(scrubbed, Some(frame));

        // A second free must not run the callback again: zeroing a frame that
        // another allocation may own would be a use-after-free write.
        let mut second = None;
        assert_eq!(
            allocator.free_with(frame, |freed| second = Some(freed)),
            Err(FreeError::DoubleFree)
        );
        assert_eq!(second, None);
    }

    #[test]
    fn contiguous_allocation_honours_alignment_and_limit() {
        let mut allocator = allocator();
        let frame = allocator.alloc_contiguous(4, 8 * PAGE_SIZE, false).unwrap();
        assert_eq!(frame.frame_number() % 8, 0);
        let mut last = frame;
        for _ in 1..4 {
            let next = allocator.alloc_frame().unwrap();
            // The four-frame run must have occupied consecutive frames.
            assert!(next.frame_number() > last.frame_number());
            last = next;
        }
        assert_eq!(
            allocator.alloc_contiguous(1, 3 * PAGE_SIZE, false),
            Err(AllocError::InvalidRequest)
        );
        assert_eq!(
            allocator.alloc_contiguous(0, PAGE_SIZE, false),
            Err(AllocError::InvalidRequest)
        );
    }

    #[test]
    fn contiguous_allocation_aligns_past_an_unaligned_free_frame() {
        let mut allocator = allocator();
        // Make frame 0 used so the first free frame is frame 1, which is not
        // aligned to eight frames. The returned run must still be aligned.
        assert_eq!(allocator.alloc_frame().unwrap().frame_number(), 0);
        let base = allocator
            .alloc_contiguous(2, 8 * PAGE_SIZE, false)
            .expect("aligned run");
        assert_eq!(base.frame_number(), 8);
    }

    #[test]
    fn reclaim_only_happens_once() {
        let mut allocator = BitmapAllocator::<16>::new();
        allocator
            .init(
                &[MemoryRegion::new(0, PAGE_SIZE)],
                &[MemoryRegion::new(2 * PAGE_SIZE, 2 * PAGE_SIZE)],
            )
            .unwrap();
        assert_eq!(allocator.reclaim_bootloader_regions(), 2);
        assert_eq!(allocator.reclaim_bootloader_regions(), 0);
        assert_eq!(allocator.stats().usable_frames, 3);
        assert!(allocator.is_usable_frame(PhysAddr::new(2 * PAGE_SIZE)));
        let frame = PhysAddr::new(2 * PAGE_SIZE);
        assert_eq!(allocator.alloc_frame(), Ok(PhysAddr::new(0)));
        assert_eq!(allocator.free(frame), Err(FreeError::DoubleFree));
    }

    #[test]
    fn zero_callback_runs_after_marking_allocated() {
        let mut allocator = allocator();
        let mut zeroed = None;
        let frame = allocator
            .alloc_frame_zeroed(|frame| zeroed = Some(frame))
            .unwrap();
        assert_eq!(zeroed, Some(frame));
        assert_eq!(allocator.stats().allocated_frames, 1);
    }

    proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
        #[test]
        fn random_sequences_never_duplicate_frames(
            operations in proptest::collection::vec(
                (0u8..5, 0u64..600),
                1..crate::test_config::proptest_size(400),
            )
        ) {
            let mut allocator = allocator();
            let mut live = HashSet::new();
            for (kind, value) in operations {
                match kind {
                    0 | 1 => {
                        if let Ok(frame) = allocator.alloc_frame() {
                            prop_assert!(live.insert(frame), "duplicate frame {frame:?}");
                        }
                    }
                    2 => {
                        let count = (value % 4 + 1) as usize;
                        if let Ok(frame) = allocator.alloc_contiguous(count, PAGE_SIZE, false) {
                            for index in 0..count as u64 {
                                let frame = PhysAddr::new(frame.get() + index * PAGE_SIZE);
                                prop_assert!(live.insert(frame), "duplicate frame {frame:?}");
                            }
                        }
                    }
                    3 => {
                        let target = PhysAddr::new((value % 600) * PAGE_SIZE);
                        if live.remove(&target) {
                            prop_assert_eq!(allocator.free(target), Ok(()));
                        } else {
                            // Freeing a frame that is not live must never succeed
                            // in a way that loses track of an allocated frame.
                            let result = allocator.free(target);
                            prop_assert!(result.is_err());
                        }
                    }
                    _ => {
                        if let Some(frame) = live.iter().next().copied() {
                            live.remove(&frame);
                            prop_assert_eq!(allocator.free(frame), Ok(()));
                        }
                    }
                }
                let stats = allocator.stats();
                prop_assert_eq!(stats.free_frames + stats.allocated_frames, stats.usable_frames);
                prop_assert!(stats.allocated_frames as usize >= live.len());
            }
            for frame in live {
                prop_assert_eq!(allocator.free(frame), Ok(()));
            }
            prop_assert_eq!(allocator.stats().free_frames, allocator.stats().usable_frames);
        }
    }
}
