//! An in-memory block device for host tests, crash injection, and fuzzing.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use centaur_block::{BlockDevice, BlockError};
use centaur_lock::SpinLock;

struct State {
    bytes: Vec<u8>,
    block_size: usize,
    writes: usize,
    abort_after: Option<usize>,
}

/// A shared in-memory block device.
///
/// Clones share the same storage, so a test can drop a filesystem, keep the
/// device, and remount from the exact bytes a crash left behind.
#[derive(Clone)]
pub struct MemDevice {
    state: Arc<SpinLock<State>>,
}

impl MemDevice {
    /// Create a zero-filled device with `blocks` blocks of `block_size` bytes.
    pub fn new(blocks: u64, block_size: usize) -> Self {
        let length = (blocks as usize).saturating_mul(block_size);
        Self {
            state: Arc::new(SpinLock::new(State {
                bytes: vec![0u8; length],
                block_size,
                writes: 0,
                abort_after: None,
            })),
        }
    }

    /// Create a device over an existing image.
    pub fn from_bytes(bytes: Vec<u8>, block_size: usize) -> Self {
        Self {
            state: Arc::new(SpinLock::new(State {
                bytes,
                block_size,
                writes: 0,
                abort_after: None,
            })),
        }
    }

    /// A copy of the current image.
    pub fn image(&self) -> Vec<u8> {
        self.state.lock().bytes.clone()
    }

    /// Number of completed writes.
    pub fn write_count(&self) -> usize {
        self.state.lock().writes
    }

    /// Abort (return `Io`) after the Nth write, including that write.
    ///
    /// This models power loss after the device accepted the write but before
    /// the filesystem could flush or write the next structure.
    pub fn abort_after(&self, writes: usize) {
        self.state.lock().abort_after = Some(writes);
    }

    /// Disable crash injection.
    pub fn clear_abort(&self) {
        let mut state = self.state.lock();
        state.abort_after = None;
        state.writes = 0;
    }

    /// Reset the write counter without changing the image.
    pub fn reset_writes(&self) {
        self.state.lock().writes = 0;
    }

    fn checked_offset(state: &State, lba: u64, length: usize) -> Result<usize, BlockError> {
        if state.block_size == 0 || !length.is_multiple_of(state.block_size) {
            return Err(BlockError::InvalidArgument);
        }
        let offset = lba
            .checked_mul(state.block_size as u64)
            .ok_or(BlockError::OutOfRange)?;
        let end = offset
            .checked_add(length as u64)
            .ok_or(BlockError::OutOfRange)?;
        if end > state.bytes.len() as u64 {
            return Err(BlockError::OutOfRange);
        }
        usize::try_from(offset).map_err(|_| BlockError::OutOfRange)
    }
}

impl BlockDevice for MemDevice {
    fn block_size(&self) -> usize {
        self.state.lock().block_size
    }

    fn block_count(&self) -> u64 {
        let state = self.state.lock();
        (state.bytes.len() as u64)
            .checked_div(state.block_size as u64)
            .unwrap_or(0)
    }

    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let state = self.state.lock();
        let offset = Self::checked_offset(&state, lba, buf.len())?;
        buf.copy_from_slice(&state.bytes[offset..offset + buf.len()]);
        Ok(())
    }

    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        let mut state = self.state.lock();
        let offset = Self::checked_offset(&state, lba, buf.len())?;
        state.bytes[offset..offset + buf.len()].copy_from_slice(buf);
        state.writes += 1;
        if let Some(limit) = state.abort_after {
            if state.writes >= limit {
                state.abort_after = Some(0); // every later write also fails
                return Err(BlockError::Io);
            }
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), BlockError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_write_round_trip_and_bounds() {
        let device = MemDevice::new(4, 512);
        let mut buffer = [0xAAu8; 512];
        device.write_blocks(1, &buffer).expect("write");
        buffer = [0u8; 512];
        device.read_blocks(1, &mut buffer).expect("read");
        assert!(buffer.iter().all(|byte| *byte == 0xAA));
        assert_eq!(
            device.read_blocks(4, &mut buffer),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            device.write_blocks(0, &[0u8; 100]),
            Err(BlockError::InvalidArgument)
        );
    }

    #[test]
    fn abort_after_writes_is_sticky() {
        let device = MemDevice::new(4, 512);
        device.abort_after(2);
        let buffer = [0u8; 512];
        assert!(device.write_blocks(0, &buffer).is_ok());
        assert_eq!(device.write_blocks(1, &buffer), Err(BlockError::Io));
        assert_eq!(device.write_blocks(2, &buffer), Err(BlockError::Io));
    }
}
