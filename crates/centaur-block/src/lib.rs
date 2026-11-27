//! A device-agnostic block-device interface.
//!
//! Phase 7 storage code talks to [`BlockDevice`] rather than to virtio-blk or
//! NVMe directly. Implementations own their own synchronisation: the trait
//! methods are called from threads, may block, and must be safe to call from
//! more than one thread (serialisation is the driver's concern).
//!
//! The trait is deliberately synchronous. Interrupt-driven completion is an
//! implementation detail: a driver that wakes a wait queue inside its interrupt
//! handler presents the same blocking `read`/`write` API.

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// The conventional 512-byte sector.
pub const SECTOR_SIZE: usize = 512;

/// Why a block operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockError {
    /// The device reported an I/O or command error.
    Io,
    /// The requested range is outside the device.
    OutOfRange,
    /// The buffer length is not a whole number of blocks.
    InvalidArgument,
    /// The device did not complete before the deadline.
    Timeout,
    /// The operation is not supported (for example flush on a read-only image).
    Unsupported,
    /// The device is not present or not initialised.
    NotReady,
}

impl core::fmt::Display for BlockError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let text = match self {
            BlockError::Io => "I/O error",
            BlockError::OutOfRange => "range outside the device",
            BlockError::InvalidArgument => "invalid argument",
            BlockError::Timeout => "device timed out",
            BlockError::Unsupported => "unsupported operation",
            BlockError::NotReady => "device not ready",
        };
        f.write_str(text)
    }
}

/// A random-access block device.
pub trait BlockDevice: Send + Sync {
    /// Logical block size in bytes.
    fn block_size(&self) -> usize;

    /// Number of addressable blocks.
    fn block_count(&self) -> u64;

    /// Total capacity in bytes, saturating at `u64::MAX`.
    fn capacity_bytes(&self) -> u64 {
        (self.block_count() as u128 * self.block_size() as u128).min(u64::MAX as u128) as u64
    }

    /// Read whole blocks starting at `lba` into `buf`.
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError>;

    /// Write whole blocks from `buf` starting at `lba`.
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError>;

    /// Flush volatile write caches. Devices without a cache return `Ok(())`.
    fn flush(&self) -> Result<(), BlockError> {
        Ok(())
    }
}

impl<T: BlockDevice + ?Sized> BlockDevice for &T {
    fn block_size(&self) -> usize {
        (**self).block_size()
    }

    fn block_count(&self) -> u64 {
        (**self).block_count()
    }

    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        (**self).read_blocks(lba, buf)
    }

    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        (**self).write_blocks(lba, buf)
    }

    fn flush(&self) -> Result<(), BlockError> {
        (**self).flush()
    }
}

/// Validate a buffer range and return the number of blocks it covers.
///
/// A zero-length operation is valid and covers zero blocks. A length that is
/// not a multiple of `block_size` is rejected rather than partially issued,
/// because a short device transfer would silently corrupt the caller's view.
pub fn checked_range(
    lba: u64,
    length: usize,
    block_size: usize,
    block_count: u64,
) -> Result<usize, BlockError> {
    if block_size == 0 || !block_size.is_power_of_two() {
        return Err(BlockError::InvalidArgument);
    }
    if length == 0 {
        return Ok(0);
    }
    if !length.is_multiple_of(block_size) {
        return Err(BlockError::InvalidArgument);
    }
    let blocks = length / block_size;
    let end = lba
        .checked_add(blocks as u64)
        .ok_or(BlockError::OutOfRange)?;
    if end > block_count {
        return Err(BlockError::OutOfRange);
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ranges_report_their_block_count() {
        assert_eq!(checked_range(0, 512, 512, 10), Ok(1));
        assert_eq!(checked_range(9, 512, 512, 10), Ok(1));
        assert_eq!(checked_range(0, 4096, 512, 10), Ok(8));
        assert_eq!(checked_range(0, 0, 512, 10), Ok(0));
        assert_eq!(
            checked_range(0, 512, 4096, 10),
            Err(BlockError::InvalidArgument)
        );
    }

    #[test]
    fn out_of_range_and_misaligned_ranges_are_rejected() {
        assert_eq!(checked_range(10, 512, 512, 10), Err(BlockError::OutOfRange));
        assert_eq!(
            checked_range(u64::MAX, 1024, 512, u64::MAX),
            Err(BlockError::OutOfRange)
        );
        assert_eq!(
            checked_range(0, 100, 512, 10),
            Err(BlockError::InvalidArgument)
        );
        assert_eq!(
            checked_range(0, 512, 0, 10),
            Err(BlockError::InvalidArgument)
        );
        assert_eq!(
            checked_range(0, 512, 500, 10),
            Err(BlockError::InvalidArgument)
        );
    }

    #[test]
    fn capacity_saturates() {
        struct Huge;
        impl BlockDevice for Huge {
            fn block_size(&self) -> usize {
                512
            }
            fn block_count(&self) -> u64 {
                u64::MAX
            }
            fn read_blocks(&self, _lba: u64, _buf: &mut [u8]) -> Result<(), BlockError> {
                Ok(())
            }
            fn write_blocks(&self, _lba: u64, _buf: &[u8]) -> Result<(), BlockError> {
                Ok(())
            }
        }
        assert_eq!(Huge.capacity_bytes(), u64::MAX);
    }
}
