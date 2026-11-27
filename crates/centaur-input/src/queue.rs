//! A fixed-capacity, allocation-free event queue.
//!
//! Input is produced from interrupt context and consumed by a thread, so the
//! queue must never allocate or block. When full it drops the *oldest* event
//! and counts the loss: the newest keystrokes are the ones a user expects to
//! survive a burst. No method panics.

/// A bounded ring buffer.
#[derive(Clone, Debug)]
pub struct EventQueue<T, const N: usize> {
    slots: [Option<T>; N],
    head: usize,
    len: usize,
    dropped: u64,
}

impl<T, const N: usize> Default for EventQueue<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> EventQueue<T, N> {
    /// Create an empty queue.
    ///
    /// A zero-capacity queue is allowed; every push is then dropped and
    /// counted, which keeps callers free of a special case.
    pub const fn new() -> Self {
        Self {
            slots: [const { None }; N],
            head: 0,
            len: 0,
            dropped: 0,
        }
    }

    /// Capacity `N`.
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Number of queued events.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// `true` when no event is queued.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// `true` when the queue is at capacity.
    pub const fn is_full(&self) -> bool {
        self.len == N
    }

    /// Number of events discarded because the queue was full.
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Push one event, dropping the oldest when full.
    pub fn push(&mut self, value: T) {
        if N == 0 {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        if self.len < N {
            let index = (self.head + self.len) % N;
            self.slots[index] = Some(value);
            self.len += 1;
        } else {
            self.slots[self.head] = Some(value);
            self.head = (self.head + 1) % N;
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    /// Pop the oldest event.
    pub fn pop(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        let index = self.head;
        let value = self.slots[index].take();
        self.head = (self.head + 1) % N;
        self.len -= 1;
        value
    }

    /// Copy up to `out.len()` events into `out`, returning the number copied.
    pub fn pop_into(&mut self, out: &mut [T]) -> usize {
        let mut count = 0;
        while count < out.len() {
            match self.pop() {
                Some(value) => {
                    out[count] = value;
                    count += 1;
                }
                None => break,
            }
        }
        count
    }

    /// Drop every queued event.
    pub fn clear(&mut self) {
        while self.pop().is_some() {}
        self.dropped = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_order_is_preserved() {
        let mut queue = EventQueue::<u8, 4>::new();
        queue.push(1);
        queue.push(2);
        queue.push(3);
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.pop(), Some(1));
        assert_eq!(queue.pop(), Some(2));
        assert_eq!(queue.pop(), Some(3));
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn a_full_queue_drops_the_oldest_event() {
        let mut queue = EventQueue::<u8, 3>::new();
        for value in 1..=5 {
            queue.push(value);
        }
        assert!(queue.is_full());
        assert_eq!(queue.dropped(), 2);
        assert_eq!(queue.pop(), Some(3));
        assert_eq!(queue.pop(), Some(4));
        assert_eq!(queue.pop(), Some(5));
    }

    #[test]
    fn a_zero_capacity_queue_never_panics() {
        let mut queue = EventQueue::<u8, 0>::new();
        assert!(queue.is_empty());
        queue.push(7);
        assert_eq!(queue.dropped(), 1);
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn pop_into_stops_at_the_available_events() {
        let mut queue = EventQueue::<u8, 4>::new();
        queue.push(1);
        queue.push(2);
        queue.push(3);
        let mut out = [0u8; 2];
        assert_eq!(queue.pop_into(&mut out), 2);
        assert_eq!(out, [1, 2]);
        assert_eq!(queue.pop(), Some(3));
    }

    #[test]
    fn clear_resets_the_drop_counter() {
        let mut queue = EventQueue::<u8, 2>::new();
        queue.push(1);
        queue.push(2);
        queue.push(3);
        assert_eq!(queue.dropped(), 1);
        queue.clear();
        assert!(queue.is_empty());
        assert_eq!(queue.dropped(), 0);
    }
}
