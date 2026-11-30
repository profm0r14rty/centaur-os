//! Pure, host-testable IPC policy.
//!
//! The kernel owns scheduler objects, capability tables, and user copies.
//! Everything that can be decided from plain integers lives here so it can be
//! unit- and property-tested without a running kernel:
//!
//! * [`BoundedQueue`] is the fixed-capacity FIFO behind one channel direction.
//!   It never allocates on a push once the capacity has been reserved, so a
//!   producer can only ever fill the bound the creator chose.
//! * [`FutexTable`] maps a futex key to a FIFO of waiter ids. [`FutexTable::wake`]
//!   returns waiters in insertion order, which is the ordering the kernel
//!   promises to userland.
//!
//! Channel payloads and transferred handles are bounded by
//! [`MAX_MESSAGE_BYTES`] and [`MAX_MESSAGE_HANDLES`]. The kernel enforces the
//! same limits before it looks at user memory.

#![no_std]
#![deny(missing_docs)]

extern crate alloc;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

/// Maximum payload carried by one channel message.
pub const MAX_MESSAGE_BYTES: usize = 4096;

/// Maximum number of capability handles moved by one channel message.
pub const MAX_MESSAGE_HANDLES: usize = 8;

/// Default number of messages a channel direction can hold.
pub const CHANNEL_CAPACITY: usize = 16;

/// The queue is full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Full;

/// A fixed-capacity FIFO queue.
///
/// The capacity is chosen when the queue is created and never changes. Pushing
/// into a full queue fails with [`Full`] instead of growing, which is what makes
/// channel backpressure possible.
#[derive(Clone, Debug)]
pub struct BoundedQueue<T> {
    slots: VecDeque<T>,
    capacity: usize,
}

impl<T> BoundedQueue<T> {
    /// Create an empty queue that can hold at most `capacity` items.
    pub fn new(capacity: usize) -> Self {
        Self {
            slots: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// The maximum number of items.
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of queued items.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether the queue holds no items.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Whether a push would fail.
    pub fn is_full(&self) -> bool {
        self.slots.len() >= self.capacity
    }

    /// Append `item`, or fail when the queue is full.
    pub fn push(&mut self, item: T) -> Result<(), Full> {
        if self.is_full() {
            return Err(Full);
        }
        self.slots.push_back(item);
        Ok(())
    }

    /// Prepend `item`, or fail when the queue is full.
    ///
    /// Used to put a message back after a user-buffer copy failed, so a failed
    /// receive does not silently drop a message.
    pub fn push_front(&mut self, item: T) -> Result<(), Full> {
        if self.is_full() {
            return Err(Full);
        }
        self.slots.push_front(item);
        Ok(())
    }

    /// Remove and return the oldest item.
    pub fn pop(&mut self) -> Option<T> {
        self.slots.pop_front()
    }

    /// Borrow the oldest item without removing it.
    pub fn peek(&self) -> Option<&T> {
        self.slots.front()
    }
}

/// A FIFO of futex waiters keyed by an opaque address.
///
/// The kernel keys waiters by the physical address of the futex word, so two
/// processes that share a page through a VMO also share a wait bucket. The
/// table only stores ids; blocking and waking are the scheduler's job.
#[derive(Clone, Debug, Default)]
pub struct FutexTable {
    buckets: BTreeMap<u64, VecDeque<u64>>,
}

impl FutexTable {
    /// Create an empty table.
    pub const fn new() -> Self {
        Self {
            buckets: BTreeMap::new(),
        }
    }

    /// Append `id` to the bucket for `key`.
    ///
    /// Returns `false` when the id is already queued for that key, so a stray
    /// retry cannot create duplicate wakeups.
    pub fn wait(&mut self, key: u64, id: u64) -> bool {
        let bucket = self.buckets.entry(key).or_default();
        if bucket.contains(&id) {
            return false;
        }
        bucket.push_back(id);
        true
    }

    /// Remove and return up to `count` waiters in FIFO order.
    ///
    /// `count == usize::MAX` wakes every waiter. Empty buckets are removed so a
    /// process that uses many transient futex words does not leave permanent
    /// entries behind.
    pub fn wake(&mut self, key: u64, count: usize) -> Vec<u64> {
        let Some(bucket) = self.buckets.get_mut(&key) else {
            return Vec::new();
        };
        let take = count.min(bucket.len());
        let woken: Vec<u64> = bucket.drain(..take).collect();
        if bucket.is_empty() {
            self.buckets.remove(&key);
        }
        woken
    }

    /// Remove `id` from the bucket for `key`.
    ///
    /// Returns `true` when the id was still queued, which means the wakeup was a
    /// timeout rather than a real [`Self::wake`].
    pub fn remove(&mut self, key: u64, id: u64) -> bool {
        let Some(bucket) = self.buckets.get_mut(&key) else {
            return false;
        };
        let Some(index) = bucket.iter().position(|queued| *queued == id) else {
            return false;
        };
        bucket.remove(index);
        if bucket.is_empty() {
            self.buckets.remove(&key);
        }
        true
    }

    /// Remove `id` from every bucket, returning the number of queues it was in.
    ///
    /// Used when a thread is retired: a killed thread may still be linked in a
    /// bucket if it never resumed to run its own removal.
    pub fn remove_thread(&mut self, id: u64) -> usize {
        let mut removed = 0;
        let keys: Vec<u64> = self.buckets.keys().copied().collect();
        for key in keys {
            if let Some(bucket) = self.buckets.get_mut(&key) {
                while let Some(index) = bucket.iter().position(|queued| *queued == id) {
                    bucket.remove(index);
                    removed += 1;
                }
                if bucket.is_empty() {
                    self.buckets.remove(&key);
                }
            }
        }
        removed
    }

    /// Number of waiters queued for `key`.
    pub fn waiter_count(&self, key: u64) -> usize {
        self.buckets.get(&key).map_or(0, VecDeque::len)
    }

    /// Whether no waiter is queued for any key.
    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_queue_is_fifo_and_bounded() {
        let mut queue = BoundedQueue::new(2);
        assert!(queue.is_empty());
        assert_eq!(queue.push(1), Ok(()));
        assert_eq!(queue.push(2), Ok(()));
        assert_eq!(queue.push(3), Err(Full));
        assert!(queue.is_full());
        assert_eq!(queue.pop(), Some(1));
        assert_eq!(queue.pop(), Some(2));
        assert_eq!(queue.pop(), None);
        assert_eq!(queue.push(3), Ok(()));
    }

    #[test]
    fn push_front_restores_order() {
        let mut queue = BoundedQueue::new(2);
        queue.push(1).expect("space");
        queue.push(2).expect("space");
        let item = queue.pop().expect("item");
        queue.push_front(item).expect("space");
        assert_eq!(queue.pop(), Some(1));
        assert_eq!(queue.pop(), Some(2));
    }

    #[test]
    fn zero_capacity_queue_is_always_full() {
        let mut queue = BoundedQueue::<u8>::new(0);
        assert!(queue.is_full());
        assert_eq!(queue.push(1), Err(Full));
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn futex_wake_is_fifo_and_bounded() {
        let mut table = FutexTable::new();
        assert!(table.wait(0x1000, 7));
        assert!(table.wait(0x1000, 8));
        assert!(table.wait(0x1000, 9));
        assert!(!table.wait(0x1000, 8));
        assert_eq!(table.waiter_count(0x1000), 3);
        assert_eq!(table.wake(0x1000, 2), alloc::vec![7, 8]);
        assert_eq!(table.waiter_count(0x1000), 1);
        assert_eq!(table.wake(0x1000, usize::MAX), alloc::vec![9]);
        assert!(table.is_empty());
    }

    #[test]
    fn futex_remove_reports_timeouts() {
        let mut table = FutexTable::new();
        table.wait(7, 1);
        assert!(table.remove(7, 1));
        assert!(!table.remove(7, 1));
        assert!(table.is_empty());
    }

    proptest::proptest! {
        #[test]
        fn queue_never_exceeds_capacity(
            capacity in 0usize..32,
            pushes in proptest::collection::vec(0u8..=1u8, 0..128),
        ) {
            let mut queue = BoundedQueue::new(capacity);
            let mut expected: Vec<u8> = Vec::new();
            for op in pushes {
                if op == 0 {
                    if queue.push(0).is_ok() {
                        expected.push(0);
                    }
                } else {
                    let actual = queue.pop();
                    let modelled = if expected.is_empty() {
                        None
                    } else {
                        Some(expected.remove(0))
                    };
                    assert_eq!(actual, modelled);
                }
                assert!(queue.len() <= capacity);
                assert_eq!(queue.len(), expected.len(), "len must match model");
            }
        }

        #[test]
        fn futex_wake_never_returns_more_than_queued(
            ids in proptest::collection::vec(0u64..16, 0..64),
            count in 0usize..32,
        ) {
            let mut table = FutexTable::new();
            for id in &ids {
                table.wait(42, *id);
            }
            let unique = {
                let mut unique = ids.clone();
                unique.sort_unstable();
                unique.dedup();
                unique
            };
            let woken = table.wake(42, count);
            assert!(woken.len() <= unique.len());
            assert!(woken.len() <= count);
            assert_eq!(table.waiter_count(42), unique.len() - woken.len());
        }
    }
}
