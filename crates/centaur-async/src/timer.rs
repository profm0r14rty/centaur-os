//! A deadline queue for the executor.
//!
//! Timers live in the executor rather than in the ring, so a sleep costs no
//! system call and the executor can coalesce many sleeps onto one reactor wait:
//! it blocks until the earliest deadline or until the reactor reports progress,
//! whichever comes first.
//!
//! The queue is a sorted vector. Userland keeps tens of timers, not tens of
//! thousands, so insertion is `O(n)` and the next deadline is `O(1)`. The kernel
//! keeps its own hashed wheel for operation deadlines.

extern crate alloc;

use alloc::vec::Vec;

/// A deadline queue: `(deadline, value)` sorted by deadline.
///
/// Equal deadlines stay in insertion order, so timers that expire together run
/// in the order they were armed.
#[derive(Debug)]
pub struct TimerQueue<T> {
    entries: Vec<(u64, u64, T)>,
    sequence: u64,
}

impl<T> Default for TimerQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> TimerQueue<T> {
    /// Create an empty queue.
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            sequence: 0,
        }
    }

    /// Number of armed timers.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no timer is armed.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Arm `value` at `deadline` nanoseconds.
    pub fn insert(&mut self, deadline: u64, value: T) {
        let sequence = self.sequence;
        self.sequence = sequence.wrapping_add(1);
        let position = self
            .entries
            .binary_search_by(|(candidate, order, _)| {
                (candidate, order).cmp(&(&deadline, &sequence))
            })
            .unwrap_or_else(|position| position);
        self.entries.insert(position, (deadline, sequence, value));
    }

    /// The earliest armed deadline.
    pub fn next_deadline(&self) -> Option<u64> {
        self.entries.first().map(|(deadline, _, _)| *deadline)
    }

    /// Remove every timer due at or before `now`, in deadline order.
    pub fn pop_due(&mut self, now: u64) -> Vec<T> {
        let due_count = self
            .entries
            .iter()
            .take_while(|(deadline, _, _)| *deadline <= now)
            .count();
        let mut due = Vec::with_capacity(due_count);
        for (_, _, value) in self.entries.drain(..due_count) {
            due.push(value);
        }
        due
    }

    /// Drop every armed timer.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expires_in_deadline_order() {
        let mut queue = TimerQueue::new();
        queue.insert(30, 'c');
        queue.insert(10, 'a');
        queue.insert(20, 'b');
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.next_deadline(), Some(10));
        assert_eq!(queue.pop_due(9), alloc::vec![]);
        assert_eq!(queue.pop_due(10), alloc::vec!['a']);
        assert_eq!(queue.pop_due(100), alloc::vec!['b', 'c']);
        assert!(queue.is_empty());
        assert_eq!(queue.next_deadline(), None);
    }

    #[test]
    fn equal_deadlines_keep_insertion_order() {
        let mut queue = TimerQueue::new();
        queue.insert(5, 1);
        queue.insert(5, 2);
        queue.insert(5, 3);
        assert_eq!(queue.pop_due(5), alloc::vec![1, 2, 3]);
    }

    #[test]
    fn a_zero_duration_timer_is_due_immediately() {
        let mut queue = TimerQueue::new();
        queue.insert(0, "now");
        assert_eq!(queue.pop_due(0), alloc::vec!["now"]);
    }

    #[test]
    fn clearing_drops_every_timer() {
        let mut queue = TimerQueue::new();
        queue.insert(1, 1);
        queue.insert(2, 2);
        queue.clear();
        assert!(queue.is_empty());
        assert_eq!(queue.next_deadline(), None);
        assert_eq!(queue.pop_due(u64::MAX), alloc::vec![]);
    }

    proptest::proptest! {
        #[test]
        fn every_timer_fires_exactly_once(
            deadlines in proptest::collection::vec(0u64..1_000, 0..64),
            now in 0u64..1_200,
        ) {
            let mut queue = TimerQueue::new();
            for (index, deadline) in deadlines.iter().enumerate() {
                queue.insert(*deadline, index);
            }
            let armed = queue.len();
            let due = queue.pop_due(now);
            let expected = deadlines.iter().filter(|deadline| **deadline <= now).count();
            assert_eq!(due.len(), expected);
            assert_eq!(queue.len(), armed - expected);
            // Every remaining timer is strictly in the future.
            assert!(queue.next_deadline().is_none_or(|deadline| deadline > now));
            // No value appears twice.
            for (position, value) in due.iter().enumerate() {
                assert!(!due[..position].contains(value));
            }
        }
    }
}
