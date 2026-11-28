//! A fixed-capacity byte ring used for the send and receive streams.

/// A byte ring with a fixed capacity.
#[derive(Clone, Debug)]
pub struct RingBuf {
    buffer: alloc::vec::Vec<u8>,
    head: usize,
    length: usize,
}

impl RingBuf {
    /// Allocate a zeroed ring of `capacity` bytes.
    pub fn with_capacity(capacity: u32) -> Self {
        Self {
            buffer: alloc::vec![0; capacity as usize],
            head: 0,
            length: 0,
        }
    }

    /// Capacity in bytes.
    pub fn capacity(&self) -> u32 {
        self.buffer.len() as u32
    }

    /// Bytes currently stored.
    pub fn len(&self) -> u32 {
        self.length as u32
    }

    /// Whether the ring is empty.
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// Free space in bytes.
    pub fn free(&self) -> u32 {
        self.capacity() - self.len()
    }

    /// Append bytes, returning how many were accepted.
    pub fn write(&mut self, bytes: &[u8]) -> usize {
        let count = bytes.len().min(self.free() as usize);
        if count == 0 {
            return 0;
        }
        let capacity = self.buffer.len();
        let tail = (self.head + self.length) % capacity;
        let first = (capacity - tail).min(count);
        self.buffer[tail..tail + first].copy_from_slice(&bytes[..first]);
        if first < count {
            self.buffer[..count - first].copy_from_slice(&bytes[first..count]);
        }
        self.length += count;
        count
    }

    /// Read and remove bytes, returning how many were copied.
    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let count = out.len().min(self.length);
        if count == 0 {
            return 0;
        }
        let capacity = self.buffer.len();
        let first = (capacity - self.head).min(count);
        out[..first].copy_from_slice(&self.buffer[self.head..self.head + first]);
        if first < count {
            out[first..count].copy_from_slice(&self.buffer[..count - first]);
        }
        self.head = (self.head + count) % capacity;
        self.length -= count;
        count
    }

    /// Return up to `max` bytes at `offset` as at most two slices.
    ///
    /// `offset` must not exceed [`RingBuf::len`].
    pub fn peek(&self, offset: u32, max: u32) -> (&[u8], &[u8]) {
        let offset = offset as usize;
        if offset >= self.length {
            return (&[], &[]);
        }
        let count = (self.length - offset).min(max as usize);
        let capacity = self.buffer.len();
        let start = (self.head + offset) % capacity;
        let first = (capacity - start).min(count);
        if first == count {
            (&self.buffer[start..start + count], &[])
        } else {
            (
                &self.buffer[start..start + first],
                &self.buffer[..count - first],
            )
        }
    }

    /// Remove `count` bytes from the front.
    pub fn consume(&mut self, count: u32) {
        let count = (count as usize).min(self.length);
        self.head = (self.head + count) % self.buffer.len();
        self.length -= count;
    }

    /// Remove every byte.
    pub fn clear(&mut self) {
        self.head = 0;
        self.length = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_read_round_trip_across_the_wrap() {
        let mut ring = RingBuf::with_capacity(8);
        assert_eq!(ring.write(b"abcdef"), 6);
        assert_eq!(ring.free(), 2);
        let mut out = [0u8; 4];
        assert_eq!(ring.read(&mut out), 4);
        assert_eq!(&out, b"abcd");
        assert_eq!(ring.write(b"ghij"), 4);
        assert_eq!(ring.len(), 6);
        let mut out = [0u8; 8];
        assert_eq!(ring.read(&mut out), 6);
        assert_eq!(&out[..6], b"efghij");
        assert!(ring.is_empty());
    }

    #[test]
    fn peek_returns_at_most_two_slices() {
        let mut ring = RingBuf::with_capacity(8);
        ring.write(b"abcdef");
        ring.read(&mut [0u8; 5]);
        ring.write(b"ghijklm");
        assert_eq!(ring.len(), 8);
        let (first, second) = ring.peek(0, 8);
        let mut joined = alloc::vec::Vec::new();
        joined.extend_from_slice(first);
        joined.extend_from_slice(second);
        assert_eq!(joined, b"fghijklm");
    }

    #[test]
    fn overlong_operations_are_clamped() {
        let mut ring = RingBuf::with_capacity(4);
        assert_eq!(ring.write(b"123456"), 4);
        assert_eq!(ring.read(&mut [0u8; 8]), 4);
        ring.consume(100);
        assert!(ring.is_empty());
        assert_eq!(ring.peek(1, 1).0.len(), 0);
    }

    proptest::proptest! {
        #[test]
        fn stream_is_preserved(
            operations in proptest::collection::vec((0u8..2, proptest::collection::vec(0u8..=255, 1..16)), 1..64)
        ) {
            let mut ring = RingBuf::with_capacity(32);
            let mut model = alloc::collections::VecDeque::new();
            for (kind, bytes) in operations {
                if kind == 0 {
                    let accepted = ring.write(&bytes);
                    model.extend(bytes[..accepted].iter().copied());
                } else {
                    let mut out = alloc::vec![0u8; bytes.len()];
                    let count = ring.read(&mut out);
                    for byte in &out[..count] {
                        proptest::prop_assert_eq!(*byte, model.pop_front().unwrap());
                    }
                }
                proptest::prop_assert_eq!(ring.len() as usize, model.len());
            }
        }
    }
}
