//! A bounded byte ring for kernel pipes.
//!
//! The kernel owns the locks, wait queues, and capability handles; this crate
//! owns only the ordered byte storage, so the trickiest part is host-testable
//! and free of unsafe code. Every operation is bounded and never panics: a
//! short push/pop consumes or produces as much as fits.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

/// Default capacity of one kernel pipe, in bytes.
pub const PIPE_CAPACITY: usize = 64 * 1024;

/// A fixed-capacity FIFO of bytes.
pub struct Ring {
    bytes: Vec<u8>,
    head: usize,
    len: usize,
}

impl Ring {
    /// An empty ring with `capacity` bytes of storage (at least one).
    pub fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            bytes: vec![0u8; capacity],
            head: 0,
            len: 0,
        }
    }

    /// An empty ring of [`PIPE_CAPACITY`].
    pub fn new() -> Self {
        Self::with_capacity(PIPE_CAPACITY)
    }

    /// Total storage, in bytes.
    pub fn capacity(&self) -> usize {
        self.bytes.len()
    }

    /// Bytes currently queued.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no bytes are queued.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether the ring has no free space.
    pub fn is_full(&self) -> bool {
        self.len == self.bytes.len()
    }

    /// Free space, in bytes.
    pub fn space(&self) -> usize {
        self.bytes.len() - self.len
    }

    /// Index of the byte `offset` positions after the head.
    fn index(&self, offset: usize) -> usize {
        let capacity = self.bytes.len();
        let start = self.head + offset;
        if start >= capacity {
            start - capacity
        } else {
            start
        }
    }

    /// Append up to `data.len()` bytes; returns how many were queued.
    ///
    /// A partial append is normal when the ring is nearly full.
    pub fn push(&mut self, data: &[u8]) -> usize {
        let count = data.len().min(self.space());
        for (offset, byte) in data.iter().take(count).enumerate() {
            let index = self.index(self.len + offset);
            self.bytes[index] = *byte;
        }
        self.len += count;
        count
    }

    /// Copy up to `out.len()` queued bytes without consuming them.
    pub fn peek(&self, out: &mut [u8]) -> usize {
        let count = out.len().min(self.len);
        for (offset, slot) in out.iter_mut().take(count).enumerate() {
            *slot = self.bytes[self.index(offset)];
        }
        count
    }

    /// Consume up to `count` bytes that were previously peeked.
    ///
    /// `count` is clamped to the queued length, so a stale caller cannot make
    /// the head overtake the tail.
    pub fn discard(&mut self, count: usize) {
        let count = count.min(self.len);
        if count == 0 {
            return;
        }
        let capacity = self.bytes.len();
        self.head = (self.head + count) % capacity;
        self.len -= count;
        if self.len == 0 {
            self.head = 0;
        }
    }

    /// Copy out and consume up to `out.len()` bytes; returns the count.
    pub fn pop(&mut self, out: &mut [u8]) -> usize {
        let count = self.peek(out);
        self.discard(count);
        count
    }

    /// Drop every queued byte.
    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }
}

impl Default for Ring {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use proptest::prelude::*;

    #[test]
    fn fifo_order_and_wraparound() {
        let mut ring = Ring::with_capacity(4);
        assert_eq!(ring.push(b"abcd"), 4);
        assert!(ring.is_full());
        let mut out = [0u8; 2];
        assert_eq!(ring.pop(&mut out), 2);
        assert_eq!(&out, b"ab");
        assert_eq!(ring.push(b"ef"), 2);
        let mut all = [0u8; 8];
        assert_eq!(ring.pop(&mut all), 4);
        assert_eq!(&all[..4], b"cdef");
        assert!(ring.is_empty());
    }

    #[test]
    fn partial_push_and_pop_are_bounded() {
        let mut ring = Ring::with_capacity(3);
        assert_eq!(ring.push(b"abcdef"), 3);
        let mut out = [0u8; 5];
        assert_eq!(ring.pop(&mut out), 3);
        assert_eq!(&out[..3], b"abc");
        assert_eq!(ring.pop(&mut out), 0);
        assert_eq!(ring.space(), 3);
    }

    #[test]
    fn peek_then_discard_keeps_bytes_until_commit() {
        let mut ring = Ring::with_capacity(8);
        ring.push(b"hello");
        let mut out = [0u8; 8];
        assert_eq!(ring.peek(&mut out), 5);
        assert_eq!(&out[..5], b"hello");
        assert_eq!(ring.len(), 5);
        ring.discard(5);
        assert!(ring.is_empty());
        ring.discard(100);
        assert!(ring.is_empty());
    }

    #[test]
    fn zero_length_operations_are_noops() {
        let mut ring = Ring::with_capacity(1);
        assert_eq!(ring.push(b""), 0);
        let mut out = [];
        assert_eq!(ring.pop(&mut out), 0);
        assert!(ring.is_empty());
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_push_pop_is_fifo(operations in proptest::collection::vec((any::<bool>(), proptest::collection::vec(any::<u8>(), 0..64)), 0..200)) {
            let mut ring = Ring::with_capacity(37);
            let mut model: Vec<u8> = Vec::new();
            let mut scratch = [0u8; 64];
            for (is_push, data) in operations {
                if is_push {
                    let accepted = ring.push(&data);
                    model.extend_from_slice(&data[..accepted]);
                    prop_assert_eq!(ring.len(), model.len());
                } else {
                    let count = ring.pop(&mut scratch[..data.len().min(64)]);
                    prop_assert_eq!(count, data.len().min(64).min(model.len()));
                    prop_assert_eq!(&scratch[..count], &model[..count]);
                    model.drain(..count);
                }
                prop_assert!(ring.len() <= ring.capacity());
            }
            let mut rest = Vec::new();
            let mut byte = [0u8; 1];
            while ring.pop(&mut byte) == 1 {
                rest.push(byte[0]);
            }
            prop_assert_eq!(rest, model);
        }
    }
}
