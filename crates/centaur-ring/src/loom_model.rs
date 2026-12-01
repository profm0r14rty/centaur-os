//! Loom models for the SPSC publication protocol.
//!
//! These tests run only with `RUSTFLAGS=--cfg loom` and the `loom` test
//! dependency. They model the index/slot protocol rather than the real ring
//! memory, which keeps the state space small enough to exhaust.

use alloc::vec::Vec;

use loom::cell::UnsafeCell;
use loom::sync::atomic::{AtomicUsize, Ordering};
use loom::sync::Arc;

/// A single-producer/single-consumer queue of `usize` slots.
struct SpscQueue {
    head: AtomicUsize,
    tail: AtomicUsize,
    slots: Vec<UnsafeCell<usize>>,
    capacity: usize,
}

// SAFETY: the queue is SPSC by contract; the producer only writes the slot at
// `tail` and the consumer only reads the slot at `head`, with the release /
// acquire pairs on the indices publishing the hand-off. Loom checks this claim.
unsafe impl Sync for SpscQueue {}
// SAFETY: see the `Sync` impl above; ownership of each slot transfers through
// the indices.
unsafe impl Send for SpscQueue {}

impl SpscQueue {
    fn new(capacity: usize) -> Self {
        let mut slots = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            slots.push(UnsafeCell::new(0));
        }
        Self {
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            slots,
            capacity,
        }
    }

    fn push(&self, value: usize) -> bool {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= self.capacity {
            return false;
        }
        let slot = &self.slots[tail % self.capacity];
        // SAFETY: the producer owns the slot at `tail` until it publishes the
        // new tail. No other thread writes this slot.
        unsafe {
            slot.with_mut(|pointer| {
                *pointer = value;
            });
        }
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        true
    }

    fn pop(&self) -> Option<usize> {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let slot = &self.slots[head % self.capacity];
        // SAFETY: the release on `tail` made the producer's write visible, and
        // the consumer is the only reader of the slot at `head`.
        let value = unsafe { slot.with(|pointer| *pointer) };
        self.head.store(head.wrapping_add(1), Ordering::Release);
        Some(value)
    }
}

/// A bounded completion queue that counts dropped completions.
struct CompletionQueue {
    head: AtomicUsize,
    tail: AtomicUsize,
    overflow: AtomicUsize,
    capacity: usize,
}

impl CompletionQueue {
    fn new(capacity: usize) -> Self {
        Self {
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            overflow: AtomicUsize::new(0),
            capacity,
        }
    }

    fn complete(&self) {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= self.capacity {
            self.overflow.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
    }
}

#[test]
fn loom_spsc_preserves_every_item() {
    loom::model(|| {
        let queue = Arc::new(SpscQueue::new(4));
        let producer = {
            let queue = Arc::clone(&queue);
            loom::thread::spawn(move || {
                for value in 0..2usize {
                    while !queue.push(value) {
                        loom::thread::yield_now();
                    }
                }
            })
        };
        let consumer = {
            let queue = Arc::clone(&queue);
            loom::thread::spawn(move || {
                let mut seen = Vec::new();
                while seen.len() < 2 {
                    match queue.pop() {
                        Some(value) => seen.push(value),
                        None => loom::thread::yield_now(),
                    }
                }
                seen
            })
        };
        producer.join().expect("producer");
        let seen = consumer.join().expect("consumer");
        assert_eq!(seen, alloc::vec![0, 1]);
    });
}

#[test]
fn loom_cq_overflow_is_counted() {
    loom::model(|| {
        let queue = Arc::new(CompletionQueue::new(1));
        let producer = {
            let queue = Arc::clone(&queue);
            loom::thread::spawn(move || {
                queue.complete();
                queue.complete();
            })
        };
        producer.join().expect("producer");
        assert_eq!(queue.overflow.load(Ordering::Acquire), 1);
    });
}

// --- Models for the asynchronous execution path ---------------------------

/// Model of the kernel's `(begin, complete)` versus `cancel` race.
///
/// The state byte starts at `Waiting`. One thread begins the operation and
/// completes it; the other cancels it. Exactly one of them must reach a terminal
/// state, and exactly one completion may be posted. This is the invariant that
/// keeps a cancelled operation from also completing.
struct OpStateModel {
    state: AtomicUsize,
    completions: AtomicUsize,
}

const WAITING: usize = 1;
const RUNNING: usize = 2;
const COMPLETED: usize = 3;
const CANCELLED: usize = 4;

impl OpStateModel {
    fn new() -> Self {
        Self {
            state: AtomicUsize::new(WAITING),
            completions: AtomicUsize::new(0),
        }
    }

    fn compare_and_swap(&self, from: usize, to: usize) -> bool {
        self.state
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// `Waiting | Pending -> Running`.
    fn begin(&self) -> bool {
        self.compare_and_swap(WAITING, RUNNING)
    }

    /// `Running -> Completed`, posting one completion on success.
    fn complete(&self) -> bool {
        if self.compare_and_swap(RUNNING, COMPLETED) {
            self.completions.fetch_add(1, Ordering::AcqRel);
            return true;
        }
        false
    }

    /// `Waiting -> Cancelled`, posting one completion on success.
    fn cancel(&self) -> bool {
        if self.compare_and_swap(WAITING, CANCELLED) {
            self.completions.fetch_add(1, Ordering::AcqRel);
            return true;
        }
        false
    }
}

#[test]
fn loom_cancel_and_complete_have_exactly_one_winner() {
    loom::model(|| {
        let model = Arc::new(OpStateModel::new());
        let completer = {
            let model = Arc::clone(&model);
            loom::thread::spawn(move || {
                if model.begin() {
                    let _ = model.complete();
                }
            })
        };
        let canceller = {
            let model = Arc::clone(&model);
            loom::thread::spawn(move || {
                let _ = model.cancel();
            })
        };
        completer.join().expect("completer");
        canceller.join().expect("canceller");

        let state = model.state.load(Ordering::Acquire);
        assert!(state == COMPLETED || state == CANCELLED, "state {state}");
        assert_eq!(model.completions.load(Ordering::Acquire), 1);
        // Once terminal, nothing else may transition.
        assert!(!model.begin());
        assert!(!model.complete());
        assert!(!model.cancel());
        assert_eq!(model.completions.load(Ordering::Acquire), 1);
    });
}

/// Model of the bounded completion stash with two producers.
///
/// Loom checks that concurrent pushes never exceed the bound and that every
/// accepted completion is drained exactly once.
#[test]
fn loom_stash_two_producers_bound_is_never_exceeded() {
    loom::model(|| {
        let stash = Arc::new(loom::sync::Mutex::new(alloc::collections::VecDeque::new()));
        let capacity = 2usize;
        let accepted = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for producer in 0..2usize {
            let stash = Arc::clone(&stash);
            let accepted = Arc::clone(&accepted);
            let dropped = Arc::clone(&dropped);
            handles.push(loom::thread::spawn(move || {
                for value in 0..2usize {
                    let mut queue = stash.lock().unwrap();
                    if queue.len() < capacity {
                        queue.push_back(producer * 2 + value);
                        drop(queue);
                        accepted.fetch_add(1, Ordering::AcqRel);
                    } else {
                        drop(queue);
                        dropped.fetch_add(1, Ordering::AcqRel);
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().expect("producer");
        }

        let mut queue = stash.lock().unwrap();
        assert!(queue.len() <= capacity);
        let drained = queue.len();
        let mut seen = Vec::new();
        while let Some(value) = queue.pop_front() {
            assert!(!seen.contains(&value), "duplicate {value}");
            seen.push(value);
        }
        drop(queue);

        assert_eq!(
            accepted.load(Ordering::Acquire) + dropped.load(Ordering::Acquire),
            4
        );
        assert_eq!(drained, accepted.load(Ordering::Acquire));
    });
}
