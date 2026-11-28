//! A packet buffer with reserved headroom and tailroom.
//!
//! Protocol layers prepend headers as a packet travels down the stack and strip
//! them as it travels up. A single contiguous buffer with a moving `start`
//! offset makes both operations O(header) and allocation-free, which is what
//! "zero-copy header push/pop" means here: the payload bytes are never moved or
//! copied.
//!
//! The kernel pairs this layout with a DMA allocation; the host tests use the
//! same code with a plain `Vec`.

use alloc::vec;
use alloc::vec::Vec;

use crate::NetError;

/// Default packet capacity: one Ethernet frame plus slack.
pub const DEFAULT_CAPACITY: usize = 2048;
/// Default headroom: enough for Ethernet + IPv4 + TCP headers with options.
pub const DEFAULT_HEADROOM: usize = 128;
/// Default tailroom: space for a trailer or a checksum written in place.
pub const DEFAULT_TAILROOM: usize = 64;

/// A byte buffer with empty space reserved in front of and behind the payload.
#[derive(Clone, Debug)]
pub struct PacketBuf {
    storage: Vec<u8>,
    start: usize,
    end: usize,
}

impl PacketBuf {
    /// Allocate a buffer of `capacity` bytes with `headroom` bytes in front.
    ///
    /// `headroom + 1` must not exceed `capacity`; the payload starts empty.
    pub fn with_capacity(capacity: usize, headroom: usize) -> Option<Self> {
        if headroom >= capacity {
            return None;
        }
        Some(Self {
            storage: vec![0; capacity],
            start: headroom,
            end: headroom,
        })
    }

    /// Allocate a default-sized buffer with default headroom and tailroom.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY, DEFAULT_HEADROOM)
            .expect("default packet geometry is valid")
    }

    /// Wrap an existing payload after `headroom` bytes of reserved space.
    pub fn from_bytes(payload: &[u8], headroom: usize) -> Option<Self> {
        let capacity = headroom.checked_add(payload.len())?;
        let mut buffer = Self::with_capacity(capacity, headroom)?;
        buffer.push_back(payload)?;
        Some(buffer)
    }

    /// The payload bytes.
    pub fn data(&self) -> &[u8] {
        &self.storage[self.start..self.end]
    }

    /// The payload bytes, mutably.
    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.storage[self.start..self.end]
    }

    /// Payload length.
    pub fn len(&self) -> usize {
        self.end - self.start
    }

    /// Whether the payload is empty.
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// Total storage size.
    pub fn capacity(&self) -> usize {
        self.storage.len()
    }

    /// Free bytes in front of the payload.
    pub fn headroom(&self) -> usize {
        self.start
    }

    /// Free bytes behind the payload.
    pub fn tailroom(&self) -> usize {
        self.storage.len() - self.end
    }

    /// Prepend bytes, returning the new header slice.
    pub fn push_front(&mut self, bytes: &[u8]) -> Option<&mut [u8]> {
        let start = self.start.checked_sub(bytes.len())?;
        self.storage[start..self.start].copy_from_slice(bytes);
        self.start = start;
        Some(&mut self.storage[start..start + bytes.len()])
    }

    /// Reserve `len` zeroed bytes in front of the payload.
    pub fn prepend(&mut self, len: usize) -> Option<&mut [u8]> {
        let start = self.start.checked_sub(len)?;
        self.storage[start..self.start].fill(0);
        self.start = start;
        Some(&mut self.storage[start..start + len])
    }

    /// Append bytes, returning the new tail slice.
    pub fn push_back(&mut self, bytes: &[u8]) -> Option<&mut [u8]> {
        let end = self.end.checked_add(bytes.len())?;
        if end > self.storage.len() {
            return None;
        }
        self.storage[self.end..end].copy_from_slice(bytes);
        self.end = end;
        Some(&mut self.storage[self.end - bytes.len()..end])
    }

    /// Resize the tail by `len` zeroed bytes.
    pub fn append(&mut self, len: usize) -> Option<&mut [u8]> {
        let end = self.end.checked_add(len)?;
        if end > self.storage.len() {
            return None;
        }
        self.storage[self.end..end].fill(0);
        self.end = end;
        Some(&mut self.storage[self.end - len..end])
    }

    /// Remove `len` bytes from the front of the payload.
    pub fn pop_front(&mut self, len: usize) -> Option<&[u8]> {
        if len > self.len() {
            return None;
        }
        let old = self.start;
        self.start += len;
        Some(&self.storage[old..self.start])
    }

    /// Remove `len` bytes from the end of the payload.
    pub fn pop_back(&mut self, len: usize) -> Option<&[u8]> {
        if len > self.len() {
            return None;
        }
        let old = self.end;
        self.end -= len;
        Some(&self.storage[self.end..old])
    }

    /// Shorten the payload to at most `len` bytes.
    pub fn truncate(&mut self, len: usize) {
        if len < self.len() {
            self.end = self.start + len;
        }
    }

    /// Overwrite payload bytes starting at `offset`.
    pub fn write_at(&mut self, offset: usize, bytes: &[u8]) -> Result<(), NetError> {
        let end = offset.checked_add(bytes.len()).ok_or(NetError::NoSpace)?;
        if end > self.len() {
            return Err(NetError::NoSpace);
        }
        self.data_mut()[offset..end].copy_from_slice(bytes);
        Ok(())
    }

    /// Ensure at least `headroom` bytes are available in front, shifting the
    /// payload backwards if necessary.
    ///
    /// This is the only operation that moves the payload; callers use it when a
    /// lower layer has consumed more headroom than the received packet carried.
    pub fn reserve_front(&mut self, headroom: usize) -> bool {
        if self.start >= headroom {
            return true;
        }
        let shift = headroom - self.start;
        if self.tailroom() < shift {
            return false;
        }
        self.storage.copy_within(self.start..self.end, headroom);
        self.start = headroom;
        self.end += shift;
        true
    }

    /// Give the buffer back to a pool.
    pub fn reset(&mut self) {
        self.start = DEFAULT_HEADROOM.min(self.storage.len().saturating_sub(1));
        self.end = self.start;
    }
}

impl Default for PacketBuf {
    fn default() -> Self {
        Self::new()
    }
}

/// A fixed-capacity pool of [`PacketBuf`]s.
///
/// The kernel feeds received frames through a pool of DMA buffers; host tests
/// use the same type to prove that buffers are recycled without leaking their
/// headroom.
pub struct PacketPool {
    buffers: Vec<PacketBuf>,
}

impl PacketPool {
    /// Create `count` buffers of the default geometry.
    pub fn new(count: usize) -> Self {
        Self {
            buffers: (0..count).map(|_| PacketBuf::new()).collect(),
        }
    }

    /// Take a buffer out of the pool.
    pub fn take(&mut self) -> Option<PacketBuf> {
        let mut buffer = self.buffers.pop()?;
        buffer.reset();
        Some(buffer)
    }

    /// Return a buffer to the pool.
    pub fn give(&mut self, buffer: PacketBuf) {
        self.buffers.push(buffer);
    }

    /// Number of free buffers.
    pub fn free(&self) -> usize {
        self.buffers.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headroom_push_and_pop_do_not_move_the_payload() {
        let mut buffer = PacketBuf::with_capacity(64, 16).unwrap();
        buffer.push_back(b"payload").unwrap();
        let payload_address = buffer.data().as_ptr();
        buffer.push_front(b"header").unwrap();
        assert_eq!(buffer.data(), b"headerpayload");
        assert_eq!(buffer.headroom(), 10);
        buffer.pop_front(6).unwrap();
        assert_eq!(buffer.data(), b"payload");
        assert_eq!(buffer.data().as_ptr(), payload_address);
        buffer.pop_back(3).unwrap();
        assert_eq!(buffer.data(), b"payl");
    }

    #[test]
    fn overlong_operations_are_rejected_without_panicking() {
        let mut buffer = PacketBuf::with_capacity(32, 4).unwrap();
        assert!(buffer.push_back(&[0u8; 64]).is_none());
        assert!(buffer.push_front(&[0u8; 8]).is_none());
        assert!(buffer.pop_front(1).is_none());
        assert!(buffer.pop_back(1).is_none());
        assert!(buffer.prepend(64).is_none());
        assert_eq!(buffer.len(), 0);
        assert!(PacketBuf::with_capacity(8, 8).is_none());
    }

    #[test]
    fn reserve_front_shifts_only_when_needed() {
        let mut buffer = PacketBuf::with_capacity(32, 2).unwrap();
        buffer.push_back(&[7u8; 8]).unwrap();
        assert!(buffer.reserve_front(1));
        assert_eq!(buffer.headroom(), 2);
        assert!(buffer.reserve_front(10));
        assert_eq!(buffer.headroom(), 10);
        assert_eq!(buffer.data(), &[7u8; 8]);
        assert!(!buffer.reserve_front(40));
        assert_eq!(buffer.data(), &[7u8; 8]);
    }

    #[test]
    fn pool_recycles_buffers_with_clean_headroom() {
        let mut pool = PacketPool::new(2);
        assert_eq!(pool.free(), 2);
        let mut first = pool.take().unwrap();
        first.push_front(b"junk").unwrap();
        let _second = pool.take().unwrap();
        assert!(pool.take().is_none());
        pool.give(first);
        let recycled = pool.take().unwrap();
        assert!(recycled.is_empty());
        assert_eq!(recycled.headroom(), DEFAULT_HEADROOM);
    }

    proptest::proptest! {
        #[test]
        fn push_pop_sequence_preserves_the_byte_stream(
            operations in proptest::collection::vec((0u8..4, proptest::collection::vec(0u8..=255, 1..8)), 1..64)
        ) {
            let mut buffer = PacketBuf::with_capacity(4096, 256).unwrap();
            let mut model: alloc::collections::VecDeque<u8> = alloc::collections::VecDeque::new();
            for (operation, bytes) in operations {
                match operation {
                    0 => {
                        if buffer.push_back(&bytes).is_some() {
                            model.extend(bytes.iter().copied());
                        }
                    }
                    1 => {
                        if buffer.push_front(&bytes).is_some() {
                            for byte in bytes.iter().rev() {
                                model.push_front(*byte);
                            }
                        }
                    }
                    2 => {
                        let count = bytes.len().min(model.len());
                        if buffer.pop_front(count).is_some() {
                            for _ in 0..count {
                                model.pop_front();
                            }
                        }
                    }
                    _ => {
                        let count = bytes.len().min(model.len());
                        if buffer.pop_back(count).is_some() {
                            for _ in 0..count {
                                model.pop_back();
                            }
                        }
                    }
                }
                proptest::prop_assert_eq!(buffer.data(), model.make_contiguous());
            }
        }
    }
}
