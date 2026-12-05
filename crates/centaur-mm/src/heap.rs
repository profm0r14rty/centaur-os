//! Slab and large-object kernel heap core.
//!
//! The heap is generic over [`HeapBackend`], which supplies zeroed 4 KiB pages
//! and raw reads/writes. The kernel backs it with the frame allocator and the
//! page tables; host tests use a mock arena. That is what makes the allocator's
//! free-list, red-zone, and poisoning logic testable without a kernel.
//!
//! # Design
//!
//! * Eight slab classes cover 16, 32, 64, 128, 256, 512, 1024, and 2048 bytes.
//! * A slab page starts with a 48-byte header; the rest is a grid of equally
//!   sized blocks. Free blocks are linked through their first eight bytes, so
//!   the free list costs no extra memory.
//! * Requests larger than a class, or with alignment above 16, get page-grained
//!   large allocations. A 64-byte header at the first page records the page
//!   count and the user offset; a back-pointer immediately before the returned
//!   address lets `dealloc` find the header.
//! * In debug builds every fresh block is filled with `0xAA`, every freed block
//!   with `0xCC`, and an 8-byte `0xA5` red zone follows the requested size.
//!   Corruption and leak counters are exposed in [`HeapStats`].
//!
//! Slab pages are never returned to the backend. That is deliberate: a kernel
//! heap that can shrink is a later optimisation. Large allocations are unmapped
//! immediately on free.

use crate::addr::PAGE_SIZE;

/// Debug poison for freshly allocated memory.
pub const FRESH_POISON: u8 = 0xAA;
/// Debug poison for freed memory.
pub const FREED_POISON: u8 = 0xCC;
/// Red-zone byte.
pub const REDZONE_BYTE: u8 = 0xA5;
/// Size of the red zone after the requested bytes.
pub const REDZONE_SIZE: usize = 8;

/// Slab size classes in bytes.
pub const CLASS_SIZES: [usize; 8] = [16, 32, 64, 128, 256, 512, 1024, 2048];

const CLASS_COUNT: usize = CLASS_SIZES.len();
const SLAB_MAGIC: u64 = 0x534C_4142_5041_4745;
const LARGE_MAGIC: u64 = 0x4C41_5247_4542_4C4B;
const SLAB_DATA_OFFSET: u64 = 48;
const SLAB_CLASS_OFFSET: u64 = 8;
const SLAB_BLOCK_SIZE_OFFSET: u64 = 16;
const SLAB_BLOCK_COUNT_OFFSET: u64 = 24;
const SLAB_NEXT_OFFSET: u64 = 32;
const LARGE_PAGES_OFFSET: u64 = 8;
const LARGE_BASE_OFFSET: u64 = 16;
const LARGE_USER_OFFSET: u64 = 24;
const LARGE_SIZE_OFFSET: u64 = 32;
const LARGE_HEADER_SIZE: u64 = 64;

/// Supplies the heap's memory.
///
/// # Contract
///
/// `map_page` returns a zeroed, writable, page-aligned virtual address that
/// stays mapped until `unmap_page` is called for it. Reads and writes are only
/// performed inside pages returned by `map_page`.
pub trait HeapBackend {
    /// Map one zeroed 4 KiB page and return its virtual address.
    fn map_page(&mut self) -> Option<u64> {
        self.map_run(1)
    }
    /// Map `pages` consecutive zeroed virtual pages. The default implementation
    /// simply maps individual pages; backends with a virtual-address allocator
    /// should override it to guarantee reuse and contiguity.
    fn map_run(&mut self, pages: u64) -> Option<u64> {
        let base = self.map_page()?;
        for index in 1..pages {
            let Some(page) = self.map_page() else {
                for rollback in 0..index {
                    self.unmap_page(base + rollback * PAGE_SIZE);
                }
                return None;
            };
            if page != base + index * PAGE_SIZE {
                for rollback in 0..=index {
                    self.unmap_page(base + rollback * PAGE_SIZE);
                }
                return None;
            }
        }
        Some(base)
    }
    /// Unmap a page previously returned by [`HeapBackend::map_page`].
    fn unmap_page(&mut self, address: u64) {
        self.unmap_run(address, 1);
    }
    /// Unmap a run previously returned by [`HeapBackend::map_run`].
    fn unmap_run(&mut self, address: u64, pages: u64) {
        for index in 0..pages {
            self.unmap_page(address + index * PAGE_SIZE);
        }
    }
    /// Read a little-endian `u64`.
    fn read_u64(&self, address: u64) -> Option<u64>;
    /// Write a little-endian `u64`.
    fn write_u64(&mut self, address: u64, value: u64);
    /// Fill `length` bytes with `value`.
    fn fill(&mut self, address: u64, value: u8, length: usize);
    /// Read one byte.
    fn read_byte(&self, address: u64) -> Option<u8>;
}

/// Heap accounting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapStats {
    /// Successful allocations.
    pub allocations: u64,
    /// Successful frees.
    pub frees: u64,
    /// Requested bytes currently live.
    pub live_bytes: u64,
    /// Highest live-byte count observed.
    pub peak_bytes: u64,
    /// Slab pages mapped.
    pub slab_pages: u64,
    /// Large pages currently mapped.
    pub large_pages: u64,
    /// Free blocks in the slab free lists.
    pub free_blocks: u64,
    /// Red-zone or metadata violations detected.
    pub corruption: u64,
}

/// One size class.
#[derive(Clone, Copy)]
struct Class {
    block_size: usize,
    free_head: u64,
    slabs: u64,
    free_blocks: u64,
}

impl Class {
    const fn new(block_size: usize) -> Self {
        Self {
            block_size,
            free_head: 0,
            slabs: 0,
            free_blocks: 0,
        }
    }
}

/// The heap.
pub struct Heap<B: HeapBackend> {
    backend: B,
    classes: [Class; CLASS_COUNT],
    stats: HeapStats,
}

impl<B: HeapBackend> Heap<B> {
    /// Create a heap over `backend`.
    pub const fn new(backend: B) -> Self {
        Self {
            backend,
            classes: [
                Class::new(CLASS_SIZES[0]),
                Class::new(CLASS_SIZES[1]),
                Class::new(CLASS_SIZES[2]),
                Class::new(CLASS_SIZES[3]),
                Class::new(CLASS_SIZES[4]),
                Class::new(CLASS_SIZES[5]),
                Class::new(CLASS_SIZES[6]),
                Class::new(CLASS_SIZES[7]),
            ],
            stats: HeapStats {
                allocations: 0,
                frees: 0,
                live_bytes: 0,
                peak_bytes: 0,
                slab_pages: 0,
                large_pages: 0,
                free_blocks: 0,
                corruption: 0,
            },
        }
    }

    /// Current accounting.
    pub const fn stats(&self) -> HeapStats {
        self.stats
    }

    /// Allocate `size` bytes with `align` alignment.
    ///
    /// Returns `None` when the backend runs out of pages or the request cannot
    /// be represented. `size` must be non-zero.
    pub fn alloc(&mut self, size: usize, align: usize) -> Option<u64> {
        if size == 0 || !align.is_power_of_two() {
            return None;
        }
        let address = match class_for(size, align) {
            Some(index) => self.alloc_slab(index, size)?,
            None => self.alloc_large(size, align)?,
        };
        self.stats.allocations += 1;
        self.stats.live_bytes += size as u64;
        self.stats.peak_bytes = self.stats.peak_bytes.max(self.stats.live_bytes);
        Some(address)
    }

    /// Free an allocation returned by [`Heap::alloc`].
    pub fn dealloc(&mut self, address: u64, size: usize, align: usize) {
        if address == 0 {
            return;
        }
        let page = address & !(PAGE_SIZE - 1);
        if self.backend.read_u64(page) == Some(SLAB_MAGIC) {
            self.dealloc_slab(address, size);
        } else {
            self.dealloc_large(address, size, align);
        }
        self.stats.frees += 1;
        self.stats.live_bytes = self.stats.live_bytes.saturating_sub(size as u64);
    }

    /// Check the trailing red zone.
    #[cfg(debug_assertions)]
    fn redzone_ok(&self, address: u64, size: usize) -> bool {
        for offset in 0..REDZONE_SIZE {
            if self
                .backend
                .read_byte(address + size as u64 + offset as u64)
                != Some(REDZONE_BYTE)
            {
                return false;
            }
        }
        true
    }

    #[cfg(debug_assertions)]
    fn paint_redzone(&mut self, address: u64, size: usize) {
        self.backend
            .fill(address + size as u64, REDZONE_BYTE, REDZONE_SIZE);
    }

    fn alloc_slab(&mut self, index: usize, size: usize) -> Option<u64> {
        if self.classes[index].free_head == 0 {
            self.grow_class(index)?;
        }
        let class = &mut self.classes[index];
        let block = class.free_head;
        if block == 0 {
            return None;
        }
        class.free_head = self.backend.read_u64(block + class.block_size as u64 - 8)?;
        class.free_blocks -= 1;
        self.stats.free_blocks = self.stats.free_blocks.saturating_sub(1);
        #[cfg(debug_assertions)]
        {
            self.backend.fill(block, FRESH_POISON, class.block_size);
            self.paint_redzone(block, size);
        }
        Some(block)
    }

    fn grow_class(&mut self, index: usize) -> Option<()> {
        let page = self.backend.map_page()?;
        let block_size = self.classes[index].block_size;
        let block_count = (PAGE_SIZE - SLAB_DATA_OFFSET) / block_size as u64;
        if block_count == 0 {
            self.backend.unmap_page(page);
            return None;
        }
        self.backend.write_u64(page, SLAB_MAGIC);
        self.backend
            .write_u64(page + SLAB_CLASS_OFFSET, index as u64);
        self.backend
            .write_u64(page + SLAB_BLOCK_SIZE_OFFSET, block_size as u64);
        self.backend
            .write_u64(page + SLAB_BLOCK_COUNT_OFFSET, block_count);

        let first = page + SLAB_DATA_OFFSET;
        let class = &mut self.classes[index];
        let old_head = class.free_head;
        for block_index in 0..block_count {
            let block = first + block_index * block_size as u64;
            let next = if block_index + 1 < block_count {
                block + block_size as u64
            } else {
                old_head
            };
            self.backend.write_u64(block + block_size as u64 - 8, next);
        }
        class.free_head = first;
        self.backend.write_u64(page + SLAB_NEXT_OFFSET, class.slabs);
        class.slabs = page;
        class.free_blocks += block_count;
        self.stats.free_blocks += block_count;
        self.stats.slab_pages += 1;
        Some(())
    }

    fn dealloc_slab(&mut self, address: u64, size: usize) {
        let page = address & !(PAGE_SIZE - 1);
        let Some(class_index) = self.backend.read_u64(page + SLAB_CLASS_OFFSET) else {
            self.stats.corruption += 1;
            return;
        };
        if class_index as usize >= CLASS_COUNT {
            self.stats.corruption += 1;
            return;
        }
        let index = class_index as usize;
        let block_size = self.classes[index].block_size;
        let Some(count) = self.backend.read_u64(page + SLAB_BLOCK_COUNT_OFFSET) else {
            self.stats.corruption += 1;
            return;
        };
        let offset = address.saturating_sub(page + SLAB_DATA_OFFSET);
        if !offset.is_multiple_of(block_size as u64) || offset / block_size as u64 >= count {
            self.stats.corruption += 1;
            return;
        }
        #[cfg(debug_assertions)]
        if !self.redzone_ok(address, size) {
            self.stats.corruption += 1;
            return;
        }
        #[cfg(debug_assertions)]
        self.backend.fill(address, FREED_POISON, block_size);

        let class = &mut self.classes[index];
        self.backend
            .write_u64(address + block_size as u64 - 8, class.free_head);
        class.free_head = address;
        class.free_blocks += 1;
        self.stats.free_blocks += 1;
    }

    fn alloc_large(&mut self, size: usize, align: usize) -> Option<u64> {
        let prefix = LARGE_HEADER_SIZE + align as u64;
        let total = prefix
            .checked_add(size as u64)?
            .checked_add(REDZONE_SIZE as u64)?;
        let pages = total.div_ceil(PAGE_SIZE);
        let base = self.backend.map_run(pages)?;
        let user = align_up(base + LARGE_HEADER_SIZE, align as u64)?;
        #[cfg(debug_assertions)]
        self.backend
            .fill(base, FRESH_POISON, (pages * PAGE_SIZE) as usize);
        self.backend.write_u64(base, LARGE_MAGIC);
        self.backend.write_u64(base + LARGE_PAGES_OFFSET, pages);
        self.backend.write_u64(base + LARGE_BASE_OFFSET, base);
        self.backend
            .write_u64(base + LARGE_USER_OFFSET, user - base);
        self.backend
            .write_u64(base + LARGE_SIZE_OFFSET, size as u64);
        #[cfg(debug_assertions)]
        self.paint_redzone(user, size);
        self.backend.write_u64(user - 8, base);
        self.stats.large_pages += pages;
        Some(user)
    }

    fn dealloc_large(&mut self, address: u64, size: usize, _align: usize) {
        let Some(base) = self.backend.read_u64(address - 8) else {
            self.stats.corruption += 1;
            return;
        };
        if self.backend.read_u64(base) != Some(LARGE_MAGIC) {
            self.stats.corruption += 1;
            return;
        }
        let Some(pages) = self.backend.read_u64(base + LARGE_PAGES_OFFSET) else {
            self.stats.corruption += 1;
            return;
        };
        let expected = self
            .backend
            .read_u64(base + LARGE_BASE_OFFSET)
            .unwrap_or(u64::MAX);
        if expected != base || pages == 0 {
            self.stats.corruption += 1;
            return;
        }
        let stored_size = self
            .backend
            .read_u64(base + LARGE_SIZE_OFFSET)
            .unwrap_or(u64::MAX);
        if stored_size != size as u64 {
            self.stats.corruption += 1;
            return;
        }
        #[cfg(debug_assertions)]
        if !self.redzone_ok(address, size) {
            self.stats.corruption += 1;
            return;
        }
        #[cfg(debug_assertions)]
        self.backend
            .fill(base, FREED_POISON, (pages * PAGE_SIZE) as usize);
        self.stats.large_pages = self.stats.large_pages.saturating_sub(pages);
        self.unmap_large(base, pages);
    }

    fn unmap_large(&mut self, base: u64, pages: u64) {
        self.backend.unmap_run(base, pages);
    }
}

/// Map a layout to a slab class, or `None` when the request must use the
/// large/allocation path (alignment above 16, or larger than the last class).
pub fn class_for(size: usize, align: usize) -> Option<usize> {
    if align > 16 {
        return None;
    }
    let needed = size.checked_add(REDZONE_SIZE)?;
    CLASS_SIZES.iter().position(|&class| needed <= class)
}

fn align_up(value: u64, align: u64) -> Option<u64> {
    value.checked_add(align - 1).map(|v| v & !(align - 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashSet;
    use std::vec::Vec;

    const ARENA_BASE: u64 = 0x1000_0000;

    struct MockBackend {
        memory: Vec<u8>,
        next: usize,
        mapped: HashSet<u64>,
        unmapped: usize,
    }

    impl MockBackend {
        fn new() -> Self {
            Self {
                memory: std::vec![0u8; 16 * 1024 * 1024],
                next: 0,
                mapped: HashSet::new(),
                unmapped: 0,
            }
        }

        fn index(&self, address: u64, length: usize) -> Option<usize> {
            let offset = address.checked_sub(ARENA_BASE)? as usize;
            if offset.checked_add(length)? > self.memory.len() {
                return None;
            }
            Some(offset)
        }

        fn page_index(&self, address: u64) -> Option<usize> {
            let page = address & !(PAGE_SIZE - 1);
            if !self.mapped.contains(&page) {
                return None;
            }
            self.index(address, 1)
        }
    }

    impl HeapBackend for MockBackend {
        fn map_page(&mut self) -> Option<u64> {
            let page = ARENA_BASE + self.next as u64;
            if self.next + PAGE_SIZE as usize > self.memory.len() {
                return None;
            }
            self.next += PAGE_SIZE as usize;
            self.mapped.insert(page);
            Some(page)
        }

        fn unmap_page(&mut self, address: u64) {
            let page = address & !(PAGE_SIZE - 1);
            if self.mapped.remove(&page) {
                self.unmapped += 1;
            }
        }

        fn read_u64(&self, address: u64) -> Option<u64> {
            self.page_index(address)?;
            let index = self.index(address, 8)?;
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&self.memory[index..index + 8]);
            Some(u64::from_le_bytes(bytes))
        }

        fn write_u64(&mut self, address: u64, value: u64) {
            let Some(index) = self.index(address, 8) else {
                return;
            };
            self.memory[index..index + 8].copy_from_slice(&value.to_le_bytes());
        }

        fn fill(&mut self, address: u64, value: u8, length: usize) {
            let Some(index) = self.index(address, length) else {
                return;
            };
            self.memory[index..index + length].fill(value);
        }

        fn read_byte(&self, address: u64) -> Option<u8> {
            self.page_index(address)?;
            let index = self.index(address, 1)?;
            Some(self.memory[index])
        }
    }

    fn heap() -> Heap<MockBackend> {
        Heap::new(MockBackend::new())
    }

    #[test]
    fn every_size_class_round_trips() {
        let mut heap = heap();
        for size in [1usize, 8, 16, 32, 64, 128, 256, 512, 1024, 1900] {
            let addresses: Vec<u64> = (0..8).map(|_| heap.alloc(size, 8).unwrap()).collect();
            for &address in &addresses {
                assert!(heap.backend.read_byte(address).is_some());
            }
            for address in addresses {
                heap.dealloc(address, size, 8);
            }
        }
        assert_eq!(heap.stats().corruption, 0);
        assert_eq!(heap.stats().live_bytes, 0);
    }

    #[test]
    fn large_allocations_are_page_granular_and_unmapped() {
        let mut heap = heap();
        let address = heap.alloc(9000, 8).unwrap();
        assert_eq!(address % 8, 0);
        assert_eq!(heap.stats().large_pages, 3);
        heap.backend.fill(address, 0x5A, 9000);
        heap.dealloc(address, 9000, 8);
        assert_eq!(heap.stats().large_pages, 0);
        assert_eq!(heap.backend.unmapped, 3);
    }

    #[test]
    fn large_alignment_is_honoured() {
        let mut heap = heap();
        let address = heap.alloc(100, 4096).unwrap();
        assert_eq!(address % 4096, 0);
        heap.dealloc(address, 100, 4096);
    }

    #[test]
    fn redzone_corruption_is_detected_and_leaked() {
        let mut heap = heap();
        assert_eq!(heap.stats().corruption, 0);
        let address = heap.alloc(24, 8).unwrap();
        heap.backend.write_u64(address + 24, 0);
        heap.dealloc(address, 24, 8);
        assert_eq!(heap.stats().corruption, 1);
    }

    #[test]
    fn fresh_memory_is_poisoned_in_debug() {
        let mut heap = heap();
        let address = heap.alloc(32, 8).unwrap();
        assert_eq!(heap.backend.read_byte(address), Some(FRESH_POISON));
        heap.dealloc(address, 32, 8);
        assert_eq!(heap.backend.read_byte(address), Some(FREED_POISON));
    }

    proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
        #[test]
        fn random_alloc_free_never_overlaps(
            operations in proptest::collection::vec(
                (0u8..4, 1usize..crate::test_config::proptest_size(5000), 0u8..6),
                1..crate::test_config::proptest_size(300),
            )
        ) {
            let mut heap = heap();
            let mut live: Vec<(u64, usize, usize)> = Vec::new();
            for (kind, size, align_pow) in operations {
                let align = 1usize << align_pow;
                match kind {
                    0 | 1 => {
                        if let Some(address) = heap.alloc(size, align) {
                            for (other, other_size, _) in &live {
                                let end = address + size as u64;
                                let other_end = other + *other_size as u64;
                                prop_assert!(end <= *other || other_end <= address);
                            }
                            live.push((address, size, align));
                        }
                    }
                    _ => {
                        if !live.is_empty() {
                            let index = size % live.len();
                            let (address, size, align) = live.swap_remove(index);
                            heap.dealloc(address, size, align);
                        }
                    }
                }
                prop_assert_eq!(heap.stats().corruption, 0);
            }
            for (address, size, align) in live {
                heap.dealloc(address, size, align);
            }
            prop_assert_eq!(heap.stats().live_bytes, 0);
        }
    }
}
