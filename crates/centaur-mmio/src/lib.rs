//! Guarded virtual-address allocation for device MMIO mappings.
//!
//! Each device gets its own virtual range: one unmapped guard page before the
//! first device page and one after the last. An out-of-bounds register access
//! from a driver therefore faults at the edge of *that* device instead of
//! touching a neighbouring mapping. This crate owns only the address bookkeeping
//! — the kernel maps and unmaps the pages.
//!
//! The allocator is allocation-free on purpose: the local APIC and I/O APIC are
//! mapped before the kernel heap exists. A fixed table of free ranges (a
//! first-fit free list with coalescing) is enough because firmware describes
//! tens of MMIO windows, not thousands.
//!
//! ```
//! use centaur_mmio::IoSpace;
//!
//! let mut space = IoSpace::<8>::new(0x1_0000_0000, 0x1_0001_0000).unwrap();
//! let mapping = space.allocate(4096, 1).unwrap();
//! // One guard page on each side of the single mapped page.
//! assert_eq!(mapping.map_base, mapping.span_base + 4096);
//! assert_eq!(mapping.span_pages(), 3);
//! assert!(space.release(mapping));
//! ```

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

#[cfg(test)]
extern crate alloc;

/// Page size assumed by the virtual-address allocator.
pub const PAGE_SIZE: u64 = 4096;

/// Why an allocation or release failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocError {
    /// The requested byte length was zero.
    ZeroLength,
    /// The virtual range was empty, misaligned, or overflowed.
    InvalidRange,
    /// No free range was large enough for the mapping plus its guard pages.
    Exhausted,
    /// The free-range table has no slot left and the range cannot be merged.
    TableFull,
}

/// A contiguous free virtual range, page aligned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hole {
    /// First free address.
    pub base: u64,
    /// Length in bytes; always a multiple of [`PAGE_SIZE`].
    pub len: u64,
}

impl Hole {
    /// An empty hole used to initialise the fixed table.
    pub const EMPTY: Self = Self { base: 0, len: 0 };

    /// Exclusive end of the range, or `None` on overflow.
    pub const fn end(self) -> Option<u64> {
        self.base.checked_add(self.len)
    }
}

/// A reserved virtual span and the guarded range inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Allocation {
    /// First page of the whole span, including its leading guard page.
    pub span_base: u64,
    /// First *mapped* page; equal to `span_base + guard_pages * PAGE_SIZE`.
    pub map_base: u64,
    /// Number of mapped pages.
    pub pages: u64,
    /// Guard pages on each side of the mapped range.
    pub guard_pages: u64,
}

impl Allocation {
    /// Total span in pages, including both guard regions.
    pub const fn span_pages(self) -> u64 {
        self.pages + 2 * self.guard_pages
    }

    /// Total span in bytes, including both guard regions.
    pub const fn span_bytes(self) -> u64 {
        self.span_pages() * PAGE_SIZE
    }

    /// Number of mapped bytes.
    pub const fn map_bytes(self) -> u64 {
        self.pages * PAGE_SIZE
    }

    /// Whether `address` falls inside the mapped range (not the guard pages).
    pub const fn contains(self, address: u64) -> bool {
        address >= self.map_base && address - self.map_base < self.map_bytes()
    }
}

/// A first-fit virtual-address allocator with `N` free-range slots.
#[derive(Clone, Copy, Debug)]
pub struct IoSpace<const N: usize> {
    holes: [Hole; N],
    used: usize,
    start: u64,
    end: u64,
    initialised: bool,
}

impl<const N: usize> IoSpace<N> {
    /// An uninitialised space with no free range.
    ///
    /// Used for a `static` that is filled in on first use; [`Self::new`] is the
    /// normal constructor.
    pub const fn empty() -> Self {
        Self {
            holes: [Hole::EMPTY; N],
            used: 0,
            start: 0,
            end: 0,
            initialised: false,
        }
    }

    /// Create a space covering `[start, end)`.
    ///
    /// Both bounds must be page aligned and `start < end`. The whole range is
    /// initially free.
    pub fn new(start: u64, end: u64) -> Result<Self, AllocError> {
        if N == 0 || start >= end {
            return Err(AllocError::InvalidRange);
        }
        if !start.is_multiple_of(PAGE_SIZE) || !end.is_multiple_of(PAGE_SIZE) {
            return Err(AllocError::InvalidRange);
        }
        let mut space = Self::empty();
        space.holes[0] = Hole {
            base: start,
            len: end - start,
        };
        space.used = 1;
        space.start = start;
        space.end = end;
        space.initialised = true;
        Ok(space)
    }

    /// The range this space was created with, or `None` when uninitialised.
    pub const fn bounds(&self) -> Option<(u64, u64)> {
        if self.initialised {
            Some((self.start, self.end))
        } else {
            None
        }
    }

    /// Free ranges in ascending address order.
    pub fn free_ranges(&self) -> &[Hole] {
        &self.holes[..self.used]
    }

    /// Total free bytes, excluding fragmentation.
    pub fn free_bytes(&self) -> u64 {
        self.holes[..self.used].iter().map(|hole| hole.len).sum()
    }

    /// Reserve `len` bytes with `guard_pages` unmapped pages on each side.
    ///
    /// `len` is rounded up to a whole number of pages. The returned
    /// [`Allocation`] describes both the mapped pages and the enclosing span
    /// that [`Self::release`] expects back.
    pub fn allocate(&mut self, len: u64, guard_pages: u64) -> Result<Allocation, AllocError> {
        if len == 0 {
            return Err(AllocError::ZeroLength);
        }
        if !self.initialised {
            return Err(AllocError::InvalidRange);
        }
        let pages = len.div_ceil(PAGE_SIZE);
        let span_pages = pages
            .checked_add(guard_pages.checked_mul(2).ok_or(AllocError::InvalidRange)?)
            .ok_or(AllocError::InvalidRange)?;
        let span_bytes = span_pages
            .checked_mul(PAGE_SIZE)
            .ok_or(AllocError::InvalidRange)?;

        let index = self.holes[..self.used]
            .iter()
            .position(|hole| hole.len >= span_bytes)
            .ok_or(AllocError::Exhausted)?;

        let hole = self.holes[index];
        let span_base = hole.base;
        let remaining = hole.len - span_bytes;
        if remaining == 0 {
            self.holes.copy_within(index + 1..self.used, index);
            self.used -= 1;
        } else {
            self.holes[index] = Hole {
                base: hole.base + span_bytes,
                len: remaining,
            };
        }
        Ok(Allocation {
            span_base,
            map_base: span_base + guard_pages * PAGE_SIZE,
            pages,
            guard_pages,
        })
    }

    /// Return a previously allocated span to the free list.
    ///
    /// Adjacent ranges are coalesced. Returns `false` when the allocation is
    /// outside this space, overlaps another free range (a double release), or
    /// the table is full and cannot be merged. The caller has already unmapped
    /// the pages in that case; a `false` result only means the virtual range is
    /// leaked, never that live memory was handed out twice.
    pub fn release(&mut self, allocation: Allocation) -> bool {
        let guard_check = allocation.guard_pages.checked_mul(2);
        let Some(span_pages) = guard_check.and_then(|guard| allocation.pages.checked_add(guard))
        else {
            return false;
        };
        let Some(span_bytes) = span_pages.checked_mul(PAGE_SIZE) else {
            return false;
        };
        if span_bytes == 0 || !allocation.span_base.is_multiple_of(PAGE_SIZE) {
            return false;
        }
        let Some(span_end) = allocation.span_base.checked_add(span_bytes) else {
            return false;
        };
        if !self.initialised {
            return false;
        }
        if allocation.span_base < self.start || span_end > self.end {
            return false;
        }

        // Find the insertion point in ascending order.
        let index = self.holes[..self.used]
            .iter()
            .position(|hole| hole.base > allocation.span_base)
            .unwrap_or(self.used);
        if index > 0 {
            let previous = self.holes[index - 1];
            if previous.end().is_some_and(|end| end > allocation.span_base) {
                return false; // overlaps a free range: double release
            }
        }
        if index < self.used && self.holes[index].base < span_end {
            return false;
        }

        let merge_left = index > 0
            && self.holes[index - 1]
                .end()
                .is_some_and(|end| end == allocation.span_base);
        let merge_right = index < self.used && self.holes[index].base == span_end;

        match (merge_left, merge_right) {
            (true, true) => {
                self.holes[index - 1].len += span_bytes + self.holes[index].len;
                self.holes.copy_within(index + 1..self.used, index);
                self.used -= 1;
            }
            (true, false) => {
                self.holes[index - 1].len += span_bytes;
            }
            (false, true) => {
                self.holes[index] = Hole {
                    base: allocation.span_base,
                    len: span_bytes + self.holes[index].len,
                };
            }
            (false, false) => {
                if self.used == N {
                    return false;
                }
                self.holes
                    .copy_within(index..self.used, index.saturating_add(1));
                self.holes[index] = Hole {
                    base: allocation.span_base,
                    len: span_bytes,
                };
                self.used += 1;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0xffff_c000_0000_0000;
    const SPAN: u64 = 1 << 20; // 1 MiB of virtual space for the tests

    fn space() -> IoSpace<16> {
        IoSpace::new(BASE, BASE + SPAN).expect("valid range")
    }

    #[test]
    fn rejects_misaligned_and_empty_ranges() {
        assert_eq!(
            IoSpace::<4>::new(0x1000, 0x1000).err(),
            Some(AllocError::InvalidRange)
        );
        assert_eq!(
            IoSpace::<4>::new(0x1800, 0x2000).err(),
            Some(AllocError::InvalidRange)
        );
        assert_eq!(
            IoSpace::<4>::new(0x1000, 0x1800).err(),
            Some(AllocError::InvalidRange)
        );
        assert_eq!(
            IoSpace::<0>::new(0x1000, 0x2000).err(),
            Some(AllocError::InvalidRange)
        );
        assert!(IoSpace::<4>::new(0x1000, 0x2000).is_ok());
    }

    #[test]
    fn allocation_is_page_aligned_and_guarded() {
        let mut space = space();
        let mapping = space.allocate(PAGE_SIZE, 1).expect("fits");
        assert_eq!(mapping.span_base, BASE);
        assert_eq!(mapping.map_base, BASE + PAGE_SIZE);
        assert_eq!(mapping.pages, 1);
        assert_eq!(mapping.span_pages(), 3);
        assert!(!mapping.contains(BASE));
        assert!(mapping.contains(BASE + PAGE_SIZE));
        assert!(!mapping.contains(BASE + 2 * PAGE_SIZE));
    }

    #[test]
    fn lengths_round_up_to_pages() {
        let mut space = space();
        let mapping = space.allocate(1, 1).expect("fits");
        assert_eq!(mapping.pages, 1);
        let mapping = space.allocate(PAGE_SIZE + 1, 1).expect("fits");
        assert_eq!(mapping.pages, 2);
    }

    #[test]
    fn allocations_do_not_overlap_and_keep_guard_gaps() {
        let mut space = space();
        let mut all = alloc::vec::Vec::new();
        for _ in 0..4 {
            all.push(space.allocate(PAGE_SIZE, 1).expect("fits"));
        }
        for pair in all.windows(2) {
            let (low, high) = (pair[0], pair[1]);
            assert!(low.map_base + low.map_bytes() + PAGE_SIZE <= high.map_base);
        }
    }

    #[test]
    fn zero_length_and_exhaustion_are_errors() {
        let mut space = IoSpace::<4>::new(BASE, BASE + 2 * PAGE_SIZE).expect("range");
        assert_eq!(space.allocate(0, 0), Err(AllocError::ZeroLength));
        // Two pages cannot hold one page plus two guard pages.
        assert_eq!(space.allocate(PAGE_SIZE, 1), Err(AllocError::Exhausted));
        let mapping = space.allocate(PAGE_SIZE, 0).expect("no guards fits");
        assert_eq!(mapping.span_pages(), 1);
        assert!(space.allocate(PAGE_SIZE, 0).is_ok());
        assert_eq!(space.allocate(PAGE_SIZE, 0), Err(AllocError::Exhausted));
    }

    #[test]
    fn release_reuses_the_same_address() {
        let mut space = space();
        let first = space.allocate(PAGE_SIZE * 2, 1).expect("fits");
        assert!(space.release(first));
        let second = space.allocate(PAGE_SIZE * 2, 1).expect("fits again");
        assert_eq!(first, second);
    }

    #[test]
    fn adjacent_releases_coalesce() {
        let mut space = space();
        let a = space.allocate(PAGE_SIZE, 1).expect("a");
        let b = space.allocate(PAGE_SIZE, 1).expect("b");
        let before = space.free_bytes();
        assert!(space.release(a));
        assert!(space.release(b));
        assert_eq!(space.free_bytes(), before + a.span_bytes() + b.span_bytes());
        assert_eq!(space.free_ranges().len(), 1);
        assert_eq!(
            space.free_ranges()[0],
            Hole {
                base: BASE,
                len: SPAN
            }
        );
    }

    #[test]
    fn double_and_foreign_releases_are_rejected() {
        let mut space = space();
        let mapping = space.allocate(PAGE_SIZE, 1).expect("fits");
        assert!(space.release(mapping));
        assert!(!space.release(mapping));

        let other = IoSpace::<4>::new(BASE + 0x10_0000, BASE + 0x20_0000).expect("range");
        let mut other = other;
        let foreign = other.allocate(PAGE_SIZE, 1).expect("fits");
        assert!(!space.release(foreign));
    }

    #[test]
    fn full_table_merges_before_failing() {
        // Two holes: five 3-page spans exactly fill 16 pages minus one. After
        // releasing the first, a second release that is adjacent to neither
        // free range cannot be represented.
        let mut space = IoSpace::<2>::new(BASE, BASE + 16 * PAGE_SIZE).expect("range");
        let a = space.allocate(PAGE_SIZE, 1).expect("a");
        let b = space.allocate(PAGE_SIZE, 1).expect("b");
        let c = space.allocate(PAGE_SIZE, 1).expect("c");
        let d = space.allocate(PAGE_SIZE, 1).expect("d");
        let e = space.allocate(PAGE_SIZE, 1).expect("e");
        assert!(space.release(a));
        assert_eq!(space.free_ranges().len(), 2);
        // `c` is adjacent to neither free range: a third hole would be needed.
        assert!(!space.release(c));
        // Releasing the middle spans merges with `a` and frees table slots, so
        // the remaining spans fit again.
        assert!(space.release(b));
        assert!(space.release(c));
        assert!(space.release(d));
        assert!(space.release(e));
        assert_eq!(space.free_bytes(), 16 * PAGE_SIZE);
        assert_eq!(space.free_ranges().len(), 1);
    }

    #[test]
    fn large_physical_windows_fit_in_higher_half_virtual_space() {
        let start = 0xffff_c000_0000_0000;
        let mut space = IoSpace::<4>::new(start, start + (1 << 30)).expect("1 GiB window");
        let bar = space.allocate(256 << 20, 1).expect("256 MiB 64-bit BAR");
        assert_eq!(bar.map_base, start + PAGE_SIZE);
        assert!(space.release(bar));
    }

    #[test]
    fn uninitialised_space_refuses_work() {
        let mut empty = IoSpace::<4>::empty();
        assert_eq!(empty.bounds(), None);
        assert_eq!(empty.allocate(PAGE_SIZE, 1), Err(AllocError::InvalidRange));
        let mapping = Allocation {
            span_base: BASE,
            map_base: BASE + PAGE_SIZE,
            pages: 1,
            guard_pages: 1,
        };
        assert!(!empty.release(mapping));
    }

    proptest::proptest! {
        /// Random reserve/release sequences never hand out overlapping usable
        /// pages, always leave at least one guard page between neighbours, and
        /// never release a span twice.
        #[test]
        fn random_sequences_stay_consistent(
            ops in proptest::collection::vec((1u8..=3, 0u8..=9, 0u64..8), 1..60)
        ) {
            const PAGES: u64 = 256;
            let base = 0xffff_c000_0000_0000u64;
            let mut space = IoSpace::<64>::new(base, base + PAGES * PAGE_SIZE).unwrap();
            let mut live: alloc::vec::Vec<Allocation> = alloc::vec::Vec::new();
            for (kind, len_pages, guard) in ops {
                if kind <= 2 {
                    let len = (u64::from(len_pages % 4) + 1) * PAGE_SIZE;
                    if let Ok(allocation) = space.allocate(len, guard % 3) {
                        proptest::prop_assert!(allocation.map_base % PAGE_SIZE == 0);
                        proptest::prop_assert!(allocation.pages * PAGE_SIZE >= len);
                        for other in &live {
                            proptest::prop_assert!(!overlap(allocation, *other));
                        }
                        live.push(allocation);
                    }
                } else if !live.is_empty() {
                    let index = usize::from(len_pages) % live.len();
                    let allocation = live.swap_remove(index);
                    proptest::prop_assert!(space.release(allocation));
                    proptest::prop_assert!(!space.release(allocation));
                }
                check_gaps(&live);
            }
        }
    }

    fn overlap(a: Allocation, b: Allocation) -> bool {
        let (first, second) = if a.map_base < b.map_base {
            (a, b)
        } else {
            (b, a)
        };
        first.map_base + first.map_bytes() > second.map_base
    }

    fn check_gaps(all: &[Allocation]) {
        let mut sorted = alloc::vec::Vec::from(all);
        sorted.sort_by_key(|allocation| allocation.map_base);
        for pair in sorted.windows(2) {
            let (low, high) = (pair[0], pair[1]);
            let low_end = low.map_base + low.map_bytes();
            let gap = high.map_base.saturating_sub(low_end) / PAGE_SIZE;
            assert!(
                gap >= low.guard_pages + high.guard_pages,
                "gap {gap} smaller than the two guard regions"
            );
        }
    }
}
