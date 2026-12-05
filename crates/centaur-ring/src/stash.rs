//! Bounded completion stash.
//!
//! Completions are produced by several contexts (the submitter, worker threads,
//! the timer interrupt) but the completion queue has exactly one writer. Every
//! producer pushes a 16-byte record into this stash; a single drainer moves
//! records into the CQ in FIFO order. The stash is a fixed-capacity FIFO so a
//! push can never allocate, which is what makes it safe to use from an interrupt
//! handler.
//!
//! When the stash is full, a record is dropped and counted. That counter is the
//! authoritative loss signal surfaced as the ring header's `cq_overflow`: loss is
//! counted, never silent, and never corrupts the queue.

extern crate alloc;

use alloc::collections::VecDeque;

/// One completion, in the ring's 16-byte wire shape.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Completion {
    /// Copied verbatim from the submission entry.
    pub user_data: u64,
    /// Bytes transferred, zero, or a negative errno.
    pub result: i32,
    /// Reserved completion flags.
    pub flags: u32,
}

impl Completion {
    /// Build a completion.
    pub const fn new(user_data: u64, result: i32, flags: u32) -> Self {
        Self {
            user_data,
            result,
            flags,
        }
    }
}

/// A bounded multi-producer, single-drainer FIFO of completions.
#[derive(Debug)]
pub struct Stash {
    records: VecDeque<Completion>,
    capacity: usize,
    dropped: u64,
    posted: u64,
}

impl Stash {
    /// Create a stash that holds at most `capacity` records.
    ///
    /// A capacity of zero is treated as one so a push always has a defined
    /// outcome.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            records: VecDeque::with_capacity(capacity),
            capacity,
            dropped: 0,
            posted: 0,
        }
    }

    /// Maximum number of buffered records.
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of buffered records.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether no record is buffered.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Whether a push would be dropped.
    pub fn is_full(&self) -> bool {
        self.records.len() >= self.capacity
    }

    /// Buffer one completion. Returns `false` when it was dropped.
    pub fn push(&mut self, completion: Completion) -> bool {
        if self.is_full() {
            self.dropped = self.dropped.saturating_add(1);
            return false;
        }
        self.records.push_back(completion);
        true
    }

    /// Remove the oldest completion.
    pub fn pop(&mut self) -> Option<Completion> {
        self.records.pop_front()
    }

    /// Look at the oldest completion without removing it.
    pub fn peek(&self) -> Option<&Completion> {
        self.records.front()
    }

    /// Number of completions dropped because the stash was full.
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Number of completions that have passed through the stash.
    pub const fn posted(&self) -> u64 {
        self.posted
    }

    /// Record that one buffered completion was delivered to the queue.
    pub fn delivered(&mut self) {
        self.posted = self.posted.saturating_add(1);
    }

    /// Count `count` completions that were dropped because the queue was full.
    pub fn drop_counted(&mut self, count: u64) {
        self.dropped = self.dropped.saturating_add(count);
    }

    /// Discard every buffered record (ring teardown).
    pub fn clear(&mut self) {
        self.records.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(value: u64) -> Completion {
        Completion::new(value, 0, 0)
    }

    #[test]
    fn fifo_order_is_preserved() {
        let mut stash = Stash::new(4);
        for value in 0..4 {
            assert!(stash.push(record(value)));
        }
        for value in 0..4 {
            assert_eq!(stash.pop(), Some(record(value)));
        }
        assert_eq!(stash.pop(), None);
    }

    #[test]
    fn overflow_is_counted_and_never_grows() {
        let mut stash = Stash::new(2);
        assert!(stash.push(record(1)));
        assert!(stash.push(record(2)));
        assert!(!stash.push(record(3)));
        assert!(!stash.push(record(4)));
        assert_eq!(stash.len(), 2);
        assert_eq!(stash.dropped(), 2);
        assert_eq!(stash.pop(), Some(record(1)));
        // Space freed by a pop is reusable.
        assert!(stash.push(record(5)));
        assert_eq!(stash.pop(), Some(record(2)));
        assert_eq!(stash.pop(), Some(record(5)));
    }

    #[test]
    fn zero_capacity_still_has_a_defined_outcome() {
        let mut stash = Stash::new(0);
        assert_eq!(stash.capacity(), 1);
        assert!(stash.push(record(1)));
        assert!(!stash.push(record(2)));
        assert_eq!(stash.dropped(), 1);
    }

    #[test]
    fn delivered_and_dropped_accounting_is_saturating() {
        let mut stash = Stash::new(1);
        stash.delivered();
        assert_eq!(stash.posted(), 1);
        stash.drop_counted(u64::MAX);
        stash.drop_counted(1);
        assert_eq!(stash.dropped(), u64::MAX);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
        #[test]
        fn a_full_stash_never_exceeds_its_capacity(
            capacity in 1usize..=64,
            values in proptest::collection::vec(0u64..1000, 0..crate::test_config::proptest_size(512)),
        ) {
            let mut stash = Stash::new(capacity);
            let mut accepted = 0u64;
            for value in &values {
                if stash.push(record(*value)) {
                    accepted += 1;
                }
                assert!(stash.len() <= stash.capacity());
            }
            let mut drained = 0u64;
            while stash.pop().is_some() {
                drained += 1;
            }
            assert_eq!(accepted, drained);
            assert_eq!(accepted as usize + usize::try_from(stash.dropped()).unwrap(), values.len());
        }
    }
}
