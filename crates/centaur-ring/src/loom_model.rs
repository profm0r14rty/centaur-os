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
