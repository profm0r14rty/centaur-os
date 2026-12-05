//! Kernel heap backend and the global allocator.
//!
//! [`centaur_mm::heap::Heap`] owns the slab and large-object logic. This module
//! supplies its pages: a fresh frame is allocated, mapped RW+NX at the next
//! address in the heap region, and returned. Freeing a large object unmaps its
//! pages and returns the frames.
//!
//! The allocator lock is an [`IrqSpinLock`], so an interrupt handler cannot
//! re-enter the heap on the same CPU. The heap is initialised after bootloader
//! memory has been reclaimed and before any `alloc` type is constructed.

use alloc::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicBool, Ordering};

use centaur_lock::IrqSpinLock;
use centaur_log::info;
use centaur_mm::heap::{class_for, Heap, HeapBackend, HeapStats, CLASS_SIZES};
use centaur_mm::paging::Permissions;
use centaur_mm::{VirtAddr, PAGE_SIZE};

use crate::hoofprint::trace;
use crate::mm::{frame, paging};
use crate::percpu::MAX_CPUS;
use crate::sync::SyncUnsafeCell;
use crate::{cpu, percpu};
use centaur_trace::events;

/// Backend that maps heap pages on demand.
struct KernelBackend {
    /// One bit per 4 KiB heap page; set means in use.
    runs: [u64; HEAP_WORDS],
    /// First-fit search cursor in pages.
    cursor: u64,
}

/// Pages in the heap virtual region.
const HEAP_PAGES: u64 = paging::HEAP_SIZE / PAGE_SIZE;
/// Words in the heap run bitmap.
const HEAP_WORDS: usize = HEAP_PAGES.div_ceil(64) as usize;

impl KernelBackend {
    const fn new() -> Self {
        Self {
            runs: [0; HEAP_WORDS],
            cursor: 0,
        }
    }

    fn contains(&self, address: u64, length: usize) -> bool {
        let Some(end) = address.checked_add(length as u64) else {
            return false;
        };
        address >= paging::HEAP_BASE && end <= paging::HEAP_BASE + paging::HEAP_SIZE
    }

    fn is_used(&self, page: u64) -> bool {
        self.runs[(page / 64) as usize] & (1 << (page % 64)) != 0
    }

    fn set_used(&mut self, page: u64) {
        self.runs[(page / 64) as usize] |= 1 << (page % 64);
    }

    fn set_free(&mut self, page: u64) {
        self.runs[(page / 64) as usize] &= !(1 << (page % 64));
    }

    /// First-fit search for `pages` consecutive free pages, starting at the
    /// cursor and wrapping once. Runs within a 64-page word are found with bit
    /// arithmetic; a 1 GiB region makes the rare long-run fallback cheap.
    fn find_run(&self, pages: u64) -> Option<u64> {
        if pages == 0 || pages > HEAP_PAGES {
            return None;
        }
        if pages <= 64 {
            let start_word = (self.cursor / 64) as usize;
            for pass in 0..2 {
                let range = if pass == 0 {
                    start_word..HEAP_WORDS
                } else {
                    0..start_word
                };
                for word_index in range {
                    let free = !self.runs[word_index];
                    if free == 0 {
                        continue;
                    }
                    let mut candidates = free;
                    for shift in 1..pages {
                        candidates &= free >> shift;
                    }
                    if candidates != 0 {
                        let bit = candidates.trailing_zeros() as u64;
                        let start = word_index as u64 * 64 + bit;
                        if start + pages <= HEAP_PAGES {
                            return Some(start);
                        }
                    }
                }
            }
            return None;
        }
        let mut run = 0u64;
        let mut start = 0u64;
        for offset in 0..HEAP_PAGES {
            let page = (self.cursor + offset) % HEAP_PAGES;
            if self.is_used(page) {
                run = 0;
            } else {
                if run == 0 {
                    start = page;
                }
                run += 1;
                if run == pages {
                    return Some(start);
                }
            }
        }
        None
    }
}

impl HeapBackend for KernelBackend {
    fn map_page(&mut self) -> Option<u64> {
        self.map_run(1)
    }

    fn map_run(&mut self, pages: u64) -> Option<u64> {
        let start = self.find_run(pages)?;
        for page in start..start + pages {
            self.set_used(page);
        }
        self.cursor = (start + pages) % HEAP_PAGES;
        let base = paging::HEAP_BASE + start * PAGE_SIZE;

        let mut mapped = 0u64;
        while mapped < pages {
            let Some(physical) = frame::alloc_frame() else {
                break;
            };
            let Some(virtual_address) = VirtAddr::try_new(base + mapped * PAGE_SIZE) else {
                let _ = frame::free_frame(physical);
                break;
            };
            if paging::map(virtual_address, physical, Permissions::kernel_data()).is_err() {
                let _ = frame::free_frame(physical);
                break;
            }
            mapped += 1;
        }
        if mapped != pages {
            // Roll back partial mappings and the bitmap reservation.
            for page in 0..mapped {
                if let Some(virtual_address) = VirtAddr::try_new(base + page * PAGE_SIZE) {
                    if let Ok(removed) = paging::unmap(virtual_address) {
                        let _ = frame::free_frame(removed.physical);
                    }
                }
            }
            for page in start..start + pages {
                self.set_free(page);
            }
            return None;
        }
        Some(base)
    }

    fn unmap_page(&mut self, address: u64) {
        self.unmap_run(address, 1);
    }

    fn unmap_run(&mut self, address: u64, pages: u64) {
        let Some(offset) = address.checked_sub(paging::HEAP_BASE) else {
            return;
        };
        let start = offset / PAGE_SIZE;
        if start + pages > HEAP_PAGES {
            return;
        }
        for page in 0..pages {
            let virtual_address = paging::HEAP_BASE + (start + page) * PAGE_SIZE;
            if let Some(virtual_address) = VirtAddr::try_new(virtual_address) {
                if let Ok(removed) = paging::unmap(virtual_address) {
                    let _ = frame::free_frame(removed.physical);
                }
            }
            self.set_free(start + page);
        }
        self.cursor = self.cursor.min(start);
    }

    fn read_u64(&self, address: u64) -> Option<u64> {
        if !self.contains(address, 8) {
            return None;
        }
        // SAFETY: the heap core only reads pages it received from `map_page`;
        // the range check above keeps the access inside the heap region.
        Some(unsafe { core::ptr::read_volatile(address as *const u64) })
    }

    fn write_u64(&mut self, address: u64, value: u64) {
        if !self.contains(address, 8) {
            return;
        }
        // SAFETY: as in `read_u64`; the address is inside a mapped heap page.
        unsafe {
            core::ptr::write_volatile(address as *mut u64, value);
        }
    }

    fn fill(&mut self, address: u64, value: u8, length: usize) {
        if !self.contains(address, length) {
            return;
        }
        // SAFETY: as in `read_u64`; `length` is bounded to the heap region.
        unsafe {
            core::ptr::write_bytes(address as *mut u8, value, length);
        }
    }

    fn read_byte(&self, address: u64) -> Option<u8> {
        if !self.contains(address, 1) {
            return None;
        }
        // SAFETY: the address is a mapped heap byte.
        Some(unsafe { core::ptr::read_volatile(address as *const u8) })
    }
}

/// Objects kept per size class on each CPU.
const MAGAZINE_CAPACITY: usize = 32;
/// Objects moved between the global heap and a magazine at a time.
const MAGAZINE_BATCH: usize = 16;
/// Number of slab classes (must match `CLASS_SIZES`).
const MAGAZINE_CLASSES: usize = CLASS_SIZES.len();

/// A per-CPU free list for one size class.
///
/// Only the owning CPU touches a magazine, with interrupts disabled, so the
/// fields are plain pointers rather than atomics. Objects in a magazine are
/// already accounted as live by the global heap; draining returns them to the
/// slab free list under `HEAP`.
struct Magazine {
    free: [*mut u8; MAGAZINE_CAPACITY],
    len: usize,
}

// SAFETY: the pointers refer to heap blocks owned by this magazine. Only the
// owning CPU touches it, with interrupts disabled; moving the pointer value
// between CPUs (the array itself) carries no shared access.
unsafe impl Send for Magazine {}

impl Magazine {
    const fn new() -> Self {
        Self {
            free: [core::ptr::null_mut(); MAGAZINE_CAPACITY],
            len: 0,
        }
    }

    fn pop(&mut self) -> Option<*mut u8> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        Some(self.free[self.len])
    }

    fn push(&mut self, pointer: *mut u8) -> bool {
        if self.len == MAGAZINE_CAPACITY {
            return false;
        }
        self.free[self.len] = pointer;
        self.len += 1;
        true
    }
}

static MAGAZINES: [[SyncUnsafeCell<Magazine>; MAGAZINE_CLASSES]; MAX_CPUS] =
    [const { [const { SyncUnsafeCell::new(Magazine::new()) }; MAGAZINE_CLASSES] }; MAX_CPUS];

static HEAP: IrqSpinLock<Option<Heap<KernelBackend>>> = IrqSpinLock::new(None);
static INITIALISED: AtomicBool = AtomicBool::new(false);

/// Initialise the global heap. Returns `false` if it was already initialised.
pub fn init() -> bool {
    if INITIALISED.swap(true, Ordering::AcqRel) {
        return false;
    }
    let heap = Heap::new(KernelBackend::new());
    *HEAP.lock() = Some(heap);
    info!(
        target: "heap",
        "heap online at {:#x}-{:#x} ({} MiB virtual, slab classes 16..2048)",
        paging::HEAP_BASE,
        paging::HEAP_BASE + paging::HEAP_SIZE,
        paging::HEAP_SIZE / (1024 * 1024),
    );
    true
}

/// Return the heap accounting, or `None` before [`init`].
pub fn stats() -> Option<HeapStats> {
    HEAP.lock().as_ref().map(Heap::stats)
}

fn alloc(layout: Layout) -> *mut u8 {
    if layout.size() == 0 {
        return core::ptr::null_mut();
    }
    let Some(class) = class_for(layout.size(), layout.align()) else {
        return alloc_global(layout);
    };

    let flags = cpu::read_flags();
    cpu::disable_interrupts();
    let cpu = (percpu::cpu_index() as usize).min(MAX_CPUS - 1);
    // SAFETY: this CPU is the only writer of its magazine, and interrupts are
    // disabled for the whole access.
    let magazine = unsafe { &mut *MAGAZINES[cpu][class].get() };
    if let Some(pointer) = magazine.pop() {
        cpu::write_flags(flags);
        trace!(events::SLAB_ALLOC, class, pointer as usize, 0);
        return pointer;
    }

    // Refill under the global heap lock. The magazine stays private.
    let mut batch = [core::ptr::null_mut(); MAGAZINE_BATCH];
    let mut filled = 0;
    if let Some(heap) = HEAP.lock().as_mut() {
        for slot in batch.iter_mut() {
            match heap.alloc(layout.size(), layout.align()) {
                Some(address) => {
                    *slot = address as *mut u8;
                    filled += 1;
                }
                None => break,
            }
        }
    }
    if filled == 0 {
        cpu::write_flags(flags);
        return core::ptr::null_mut();
    }
    let result = batch[0];
    for &pointer in batch.iter().take(filled).skip(1) {
        let _ = magazine.push(pointer);
    }
    cpu::write_flags(flags);
    trace!(events::SLAB_ALLOC, class, result as usize, filled);
    result
}

/// Allocate directly from the global heap (large or over-aligned objects).
fn alloc_global(layout: Layout) -> *mut u8 {
    let mut guard = HEAP.lock();
    let Some(heap) = guard.as_mut() else {
        return core::ptr::null_mut();
    };
    match heap.alloc(layout.size(), layout.align()) {
        Some(address) => address as *mut u8,
        None => core::ptr::null_mut(),
    }
}

fn dealloc(pointer: *mut u8, layout: Layout) {
    if pointer.is_null() {
        return;
    }
    let Some(class) = class_for(layout.size(), layout.align()) else {
        dealloc_global(pointer, layout);
        return;
    };

    let flags = cpu::read_flags();
    cpu::disable_interrupts();
    let cpu = (percpu::cpu_index() as usize).min(MAX_CPUS - 1);
    // SAFETY: as in `alloc`; the magazine is owned by this CPU.
    let magazine = unsafe { &mut *MAGAZINES[cpu][class].get() };
    if magazine.push(pointer) {
        cpu::write_flags(flags);
        trace!(events::SLAB_FREE, class, pointer as usize, 0);
        return;
    }

    // Full: return half of the magazine to the global slab so later frees have
    // room without bouncing through the global lock every time.
    let mut drain = [core::ptr::null_mut(); MAGAZINE_BATCH];
    let mut drained = 0;
    while drained < MAGAZINE_BATCH {
        let Some(object) = magazine.pop() else {
            break;
        };
        drain[drained] = object;
        drained += 1;
    }
    if let Some(heap) = HEAP.lock().as_mut() {
        for &object in drain.iter().take(drained) {
            heap.dealloc(object as u64, layout.size(), layout.align());
        }
    }
    cpu::write_flags(flags);
    trace!(events::SLAB_FREE, class, pointer as usize, drained);
}

fn dealloc_global(pointer: *mut u8, layout: Layout) {
    if let Some(heap) = HEAP.lock().as_mut() {
        heap.dealloc(pointer as u64, layout.size(), layout.align());
    }
}

struct KernelAllocator;

// SAFETY: every pointer returned by `alloc` refers to an exclusively owned
// heap block for the requested layout, and `dealloc` receives exactly such a
// pointer. The heap lock serialises all bookkeeping.
unsafe impl GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        alloc(layout)
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        dealloc(pointer, layout);
    }
}

#[global_allocator]
static ALLOCATOR: KernelAllocator = KernelAllocator;

#[alloc_error_handler]
fn allocation_failed(layout: Layout) -> ! {
    let stats = stats();
    match stats {
        Some(stats) => panic!(
            "allocation failed: size={} align={} live={} peak={} slabs={} large_pages={} free_blocks={} corruption={}",
            layout.size(),
            layout.align(),
            stats.live_bytes,
            stats.peak_bytes,
            stats.slab_pages,
            stats.large_pages,
            stats.free_blocks,
            stats.corruption,
        ),
        None => panic!(
            "allocation failed before heap init: size={} align={}",
            layout.size(),
            layout.align()
        ),
    }
}

/// Allocate a `Box`, `Vec`, `Arc`, and `BTreeMap` to exercise every size class
/// and the large path. Returns `true` when all values survived.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    use alloc::boxed::Box;
    use alloc::collections::BTreeMap;
    use alloc::sync::Arc;
    use alloc::vec::Vec;

    let boxed = Box::new(0x1234_5678_9ABC_DEF0u64);
    let mut vector = Vec::new();
    for value in 0..4096u64 {
        vector.push(value);
    }
    let arc = Arc::new(7u32);
    let arc_clone = Arc::clone(&arc);
    let mut map = BTreeMap::new();
    for value in 0..2048u64 {
        map.insert(value, value * 3);
    }

    let passed = *boxed == 0x1234_5678_9ABC_DEF0
        && vector.len() == 4096
        && vector[4095] == 4095
        && *arc == 7
        && Arc::strong_count(&arc) == 2
        && map.len() == 2048
        && map.get(&1024) == Some(&3072);

    drop(arc_clone);
    drop(map);
    drop(vector);
    drop(boxed);
    if passed {
        crate::kqtest!("QTEST: heap ok box vec arc btree");
    }
    passed
}

/// Run a mixed-size alloc/free stress loop for `millis` milliseconds.
///
/// Slots hold a `Vec` with a tag byte at both ends. Taking a slot verifies the
/// tags before freeing, so a use-after-free or overlapping allocation shows up
/// as a mismatch rather than silent corruption.
#[cfg(feature = "selftest")]
pub fn stress_test(millis: u64) -> bool {
    use alloc::vec::Vec;

    struct Slot {
        data: Vec<u8>,
        tag: u8,
    }

    let mut slots: Vec<Option<Slot>> = Vec::with_capacity(256);
    for _ in 0..256 {
        slots.push(None);
    }

    let start = crate::time::now_ns();
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut operations = 0u64;
    let mut failures = 0u64;
    while crate::time::now_ns().saturating_sub(start) < millis.saturating_mul(1_000_000) {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let index = (rng as usize) % slots.len();
        if let Some(slot) = slots[index].take() {
            if slot.data.first() != Some(&slot.tag) || slot.data.last() != Some(&slot.tag) {
                failures += 1;
            }
        } else {
            let size = 1 + (rng as usize % 4096);
            let tag = (rng >> 32) as u8;
            let mut data = Vec::with_capacity(size);
            data.resize(size, tag);
            data[0] = tag;
            if size > 1 {
                data[size - 1] = tag;
            }
            slots[index] = Some(Slot { data, tag });
        }
        operations += 1;
        if let Some(stats) = stats() {
            if stats.corruption != 0 {
                crate::kqtest!(
                    "QTEST: heap corruption at op={} index={} live={} slabs={} large={}",
                    operations,
                    index,
                    stats.live_bytes,
                    stats.slab_pages,
                    stats.large_pages,
                );
                return false;
            }
        }
    }

    for slot in slots.drain(..).flatten() {
        if slot.data.first() != Some(&slot.tag) || slot.data.last() != Some(&slot.tag) {
            failures += 1;
        }
    }

    let stats = stats().unwrap_or_default();
    crate::kqtest!("QTEST: heap stress ok ops={} failures={} slabs={} large_pages={} free_blocks={} live={} peak={} corruption={}",
        operations,
        failures,
        stats.slab_pages,
        stats.large_pages,
        stats.free_blocks,
        stats.live_bytes,
        stats.peak_bytes,
        stats.corruption,
    );
    info!(
        target: "heap",
        "stress: {} operations, {} failures, {} slab pages, {} large pages, peak {} bytes",
        operations,
        failures,
        stats.slab_pages,
        stats.large_pages,
        stats.peak_bytes,
    );
    failures == 0 && stats.corruption == 0
}
