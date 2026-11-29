//! A small, auditable heap allocator for CentaurOS userland.
//!
//! The allocator owns no pages of its own. A [`PageSource`] supplies
//! page-aligned, `PAGE_SIZE`-byte regions on demand; in userland those regions
//! come from `vmo_map` pages, and in host tests they come from a fixed arena.
//!
//! Small allocations are carved from one-page slabs in eight power-of-two size
//! classes (16 bytes through 2 KiB). Larger allocations get a contiguous page
//! run with a header recording the run and alignment. Pages are never returned
//! to the page source in v1: freed slots go back on their class's free list and
//! are reused, so steady-state allocation does not grow the address space.
//!
//! The allocator is safe to use through [`core::alloc::GlobalAlloc`]; the
//! unsafe operations are limited to the free-list plumbing and the raw pointer
//! arithmetic that a `GlobalAlloc` implementation requires.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]

#[cfg(test)]
extern crate std;

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::hint::spin_loop;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, Ordering};

/// Number of bytes in one allocator page.
pub const PAGE_SIZE: usize = 4096;

/// Size classes in bytes. Every class is a power of two no larger than a page.
pub const SIZE_CLASSES: [usize; 8] = [16, 32, 64, 128, 256, 512, 1024, 2048];

/// A supply of page-aligned memory.
///
/// Implementations must return a pointer aligned to [`PAGE_SIZE`] whose
/// `pages * PAGE_SIZE` bytes are writable and do not overlap any live
/// allocation. They do not need to zero the memory.
pub trait PageSource {
    /// Acquire `pages` contiguous, page-aligned pages.
    fn acquire(&mut self, pages: usize) -> Option<NonNull<u8>>;

    /// Return pages previously acquired from this source.
    ///
    /// The default implementation intentionally leaks them; a source with an
    /// address-space budget may override it.
    fn release(&mut self, _pages: NonNull<u8>, _count: usize) {}
}

/// A minimal interrupt-safe spin lock.
///
/// Userland is single-threaded today, but the `GlobalAlloc` methods take
/// `&self`, so the state must still be synchronised.
struct Lock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: the spin lock serialises every access to the inner value.
unsafe impl<T: Send> Sync for Lock<T> {}
// SAFETY: the spin lock serialises every access to the inner value.
unsafe impl<T: Send> Send for Lock<T> {}

impl<T> Lock<T> {
    const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    fn lock(&self) -> Guard<'_, T> {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.locked.load(Ordering::Relaxed) {
                spin_loop();
            }
        }
        Guard { lock: self }
    }
}

struct Guard<'a, T> {
    lock: &'a Lock<T>,
}

impl<T> core::ops::Deref for Guard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard holds the lock, so no other access is in progress.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> core::ops::DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard holds the lock, so no other access is in progress.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
    }
}

/// One node on a size-class free list.
struct FreeNode {
    next: Option<NonNull<FreeNode>>,
}

/// Header placed at the start of a large (multi-page) allocation.
#[repr(C)]
struct LargeHeader {
    /// Total pages in the run.
    pages: usize,
    /// Bytes from the run start to the returned pointer.
    offset: usize,
}

/// Allocator state guarded by the heap lock.
struct State {
    /// Head of each size-class free list.
    free: [Option<NonNull<FreeNode>>; SIZE_CLASSES.len()],
    /// Bytes currently handed out (not counting per-class slack).
    allocated: usize,
    /// Pages acquired from the source.
    pages: usize,
}

impl State {
    const fn new() -> Self {
        Self {
            free: [None; SIZE_CLASSES.len()],
            allocated: 0,
            pages: 0,
        }
    }
}

/// A page-backed size-class heap.
pub struct Heap<S: PageSource> {
    source: Lock<S>,
    state: Lock<State>,
}

// SAFETY: every mutation goes through the state lock, and the page source is
// only touched while that lock is held.
unsafe impl<S: PageSource + Send> Sync for Heap<S> {}
// SAFETY: the heap owns its page source and synchronises access to it.
unsafe impl<S: PageSource + Send> Send for Heap<S> {}

impl<S: PageSource> Heap<S> {
    /// Create an empty heap over `source`.
    pub const fn new(source: S) -> Self {
        Self {
            source: Lock::new(source),
            state: Lock::new(State::new()),
        }
    }

    /// Bytes currently handed out by [`GlobalAlloc::alloc`].
    pub fn allocated_bytes(&self) -> usize {
        self.state.lock().allocated
    }

    /// Pages acquired from the page source.
    pub fn mapped_pages(&self) -> usize {
        self.state.lock().pages
    }

    /// The size class that serves `layout`, or `None` for a large allocation.
    fn class_for(layout: Layout) -> Option<usize> {
        let needed = layout.size().max(layout.align()).max(SIZE_CLASSES[0]);
        SIZE_CLASSES.iter().position(|class| *class >= needed)
    }

    /// Populate one class from a freshly acquired page.
    fn refill(&self, class_index: usize, state: &mut State) {
        let class = SIZE_CLASSES[class_index];
        let mut source = self.source.lock();
        let Some(page) = source.acquire(1) else {
            return;
        };
        state.pages += 1;
        let slots = PAGE_SIZE / class;
        for slot in 0..slots {
            // SAFETY: `page` is a writable page and `slot * class` stays inside
            // it; each slot is large enough for a `FreeNode` (8 bytes) because
            // the smallest class is 16 bytes.
            let node = unsafe { NonNull::new_unchecked(page.as_ptr().add(slot * class)) }
                .cast::<FreeNode>();
            // SAFETY: the slot is unallocated and suitably aligned for
            // `FreeNode`.
            unsafe {
                node.as_ptr().write(FreeNode {
                    next: state.free[class_index],
                })
            };
            state.free[class_index] = Some(node);
        }
    }

    /// Acquire a contiguous run of `pages` pages.
    fn acquire_run(&self, pages: usize, state: &mut State) -> Option<NonNull<u8>> {
        let mut source = self.source.lock();
        let run = source.acquire(pages)?;
        state.pages += pages;
        Some(run)
    }
}

/// Round `value` up to a multiple of `align` (a power of two).
fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

// SAFETY: the implementation is the only owner of the pages; every returned
// pointer is unique until passed to `dealloc`, and every byte range is inside a
// page acquired from the source.
unsafe impl<S: PageSource + Send> GlobalAlloc for Heap<S> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut state = self.state.lock();
        if let Some(class_index) = Self::class_for(layout) {
            if state.free[class_index].is_none() {
                drop(state);
                self.refill(class_index, &mut self.state.lock());
                state = self.state.lock();
            }
            if let Some(node) = state.free[class_index] {
                // SAFETY: `node` heads the class list and points at a free slot.
                state.free[class_index] = unsafe { node.as_ref().next };
                state.allocated += layout.size();
                return node.as_ptr().cast::<u8>();
            }
            return ptr::null_mut();
        }

        let header_size = align_up(core::mem::size_of::<LargeHeader>(), layout.align());
        let total = match layout.size().checked_add(header_size) {
            Some(total) => total,
            None => return ptr::null_mut(),
        };
        let pages = total.div_ceil(PAGE_SIZE);
        let Some(run) = self.acquire_run(pages, &mut state) else {
            return ptr::null_mut();
        };
        let header = LargeHeader {
            pages,
            offset: header_size,
        };
        // SAFETY: `run` is a fresh page run and `header_size` is inside it.
        unsafe {
            (run.as_ptr() as *mut LargeHeader).write(header);
        }
        state.allocated += layout.size();
        // SAFETY: `header_size + layout.size()` was reserved above.
        unsafe { run.as_ptr().add(header_size) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        let mut state = self.state.lock();
        state.allocated = state.allocated.saturating_sub(layout.size());
        if let Some(class_index) = Self::class_for(layout) {
            let Some(node) = NonNull::new(pointer.cast::<FreeNode>()) else {
                return;
            };
            // SAFETY: the caller guarantees `pointer` came from `alloc` with a
            // layout served by this class, so the slot is writable.
            unsafe {
                node.as_ptr().write(FreeNode {
                    next: state.free[class_index],
                })
            };
            state.free[class_index] = Some(node);
            return;
        }

        // SAFETY: a large allocation always starts with a `LargeHeader` at
        // `pointer - offset`; recompute it from the requested alignment.
        let header_size = align_up(core::mem::size_of::<LargeHeader>(), layout.align());
        // SAFETY: as above; the header was written by `alloc`.
        let header = unsafe { &*pointer.sub(header_size).cast::<LargeHeader>() };
        let (pages, offset) = (header.pages, header.offset);
        let run_pointer = pointer.wrapping_sub(offset);
        if let Some(run) = NonNull::new(run_pointer) {
            drop(state);
            let mut source = self.source.lock();
            source.release(run, pages);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::cell::RefCell;
    use std::vec::Vec;

    /// One page with an explicit 4096-byte alignment.
    #[repr(C, align(4096))]
    struct Page([u8; PAGE_SIZE]);

    impl Page {
        const fn new() -> Self {
            Self([0; PAGE_SIZE])
        }
    }

    /// A fixed arena that hands out pages from the front.
    struct Arena {
        pages: Vec<Page>,
        next: usize,
        released: RefCell<Vec<usize>>,
    }

    impl Arena {
        fn with_pages(count: usize) -> Self {
            let mut pages = Vec::with_capacity(count);
            for _ in 0..count {
                pages.push(Page::new());
            }
            Self {
                pages,
                next: 0,
                released: RefCell::new(Vec::new()),
            }
        }
    }

    impl PageSource for Arena {
        fn acquire(&mut self, pages: usize) -> Option<NonNull<u8>> {
            if self.next + pages > self.pages.len() {
                return None;
            }
            // SAFETY: the arena is preallocated and never reallocates, and the
            // requested range is inside it and page aligned.
            let pointer = unsafe { NonNull::new_unchecked(self.pages.as_mut_ptr().add(self.next)) };
            self.next += pages;
            Some(pointer.cast::<u8>())
        }

        fn release(&mut self, _pages: NonNull<u8>, count: usize) {
            self.released.borrow_mut().push(count);
        }
    }

    #[test]
    fn empty_heap_maps_nothing() {
        let heap = Heap::new(Arena::with_pages(4));
        assert_eq!(heap.mapped_pages(), 0);
        assert_eq!(heap.allocated_bytes(), 0);
    }

    #[test]
    fn small_allocations_are_aligned_and_distinct() {
        let heap = Heap::new(Arena::with_pages(4));
        let layout = Layout::from_size_align(24, 8).expect("layout");
        let mut pointers = Vec::new();
        for _ in 0..8 {
            // SAFETY: the heap serves this layout.
            let pointer = unsafe { heap.alloc(layout) };
            assert!(!pointer.is_null());
            assert_eq!(pointer as usize % 8, 0);
            assert!(!pointers.contains(&pointer));
            // SAFETY: the allocation is 24 bytes.
            unsafe { pointer.write_bytes(0xA5, 24) };
            pointers.push(pointer);
        }
        for pointer in pointers {
            // SAFETY: written above with the same layout.
            unsafe { heap.dealloc(pointer, layout) };
        }
        assert_eq!(heap.allocated_bytes(), 0);
        assert_eq!(heap.mapped_pages(), 1);
    }

    #[test]
    fn freed_slots_are_reused_without_new_pages() {
        let heap = Heap::new(Arena::with_pages(4));
        let layout = Layout::from_size_align(64, 8).expect("layout");
        // SAFETY: the heap serves this layout.
        let first = unsafe { heap.alloc(layout) };
        // SAFETY: allocated above with the same layout.
        unsafe { heap.dealloc(first, layout) };
        // SAFETY: as above.
        let second = unsafe { heap.alloc(layout) };
        assert_eq!(first, second);
        assert_eq!(heap.mapped_pages(), 1);
    }

    #[test]
    fn large_allocation_round_trips() {
        let heap = Heap::new(Arena::with_pages(64));
        let layout = Layout::from_size_align(3 * PAGE_SIZE + 17, 16).expect("layout");
        // SAFETY: the heap serves this layout.
        let pointer = unsafe { heap.alloc(layout) };
        assert!(!pointer.is_null());
        assert_eq!(pointer as usize % 16, 0);
        // SAFETY: the allocation is `layout.size()` bytes.
        unsafe {
            pointer.write_bytes(0x5A, layout.size());
            assert_eq!(*pointer, 0x5A);
        }
        assert_eq!(heap.mapped_pages(), 4);
        // SAFETY: allocated above with the same layout.
        unsafe { heap.dealloc(pointer, layout) };
        assert_eq!(heap.allocated_bytes(), 0);
    }

    #[test]
    fn exhaustion_returns_null() {
        let heap = Heap::new(Arena::with_pages(1));
        let layout = Layout::from_size_align(2 * PAGE_SIZE, 4096).expect("layout");
        // SAFETY: the heap reports failure with a null pointer.
        let pointer = unsafe { heap.alloc(layout) };
        assert!(pointer.is_null());
    }

    proptest! {
        #[test]
        fn random_alloc_free_sequences_preserve_payloads(
            operations in proptest::collection::vec((1u16..=2048u16, any::<u8>()), 1..64)
        ) {
            let heap = Heap::new(Arena::with_pages(256));
            let mut live: Vec<(*mut u8, Layout, u8)> = Vec::new();
            for (size, tag) in operations {
                let size = size as usize;
                let alignment = 1 << (size.trailing_zeros().min(6));
                let layout = Layout::from_size_align(size, alignment).expect("layout");
                if size % 3 == 0 && !live.is_empty() {
                    let (pointer, old_layout, old_tag) = live.swap_remove(live.len() - 1);
                    // SAFETY: the pointer is live with this layout and was
                    // filled with `old_tag`.
                    unsafe {
                        for offset in 0..old_layout.size() {
                            prop_assert_eq!(*pointer.add(offset), old_tag);
                        }
                        heap.dealloc(pointer, old_layout);
                    }
                } else {
                    // SAFETY: the heap serves this layout.
                    let pointer = unsafe { heap.alloc(layout) };
                    prop_assert!(!pointer.is_null());
                    // SAFETY: the allocation is `layout.size()` bytes.
                    unsafe { pointer.write_bytes(tag, layout.size()) };
                    live.push((pointer, layout, tag));
                }
            }
            for (pointer, layout, tag) in live {
                // SAFETY: each pointer is live with its layout and tag.
                unsafe {
                    for offset in 0..layout.size() {
                        prop_assert_eq!(*pointer.add(offset), tag);
                    }
                    heap.dealloc(pointer, layout);
                }
            }
            prop_assert_eq!(heap.allocated_bytes(), 0);
        }
    }
}
