//! Ring layout and index math shared by the kernel and tests.
//!
//! A ring mapping is one header page followed by the submission queue and the
//! completion queue, each rounded up to a page. Offsets are in bytes from the
//! user mapping base.

/// Size of one submission queue entry.
pub const SQE_SIZE: usize = 64;
/// Size of one completion queue entry.
pub const CQE_SIZE: usize = 16;
/// The header occupies the first page of the mapping.
pub const HEADER_SIZE: u64 = 4096;
/// Largest accepted submission queue.
pub const MAX_SQ_ENTRIES: u32 = 4096;
/// Largest accepted completion queue.
pub const MAX_CQ_ENTRIES: u32 = 16384;
/// Largest payload one ring operation may copy.
pub const MAX_OP_BYTES: usize = 1024 * 1024;

/// Why a ring geometry was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutError {
    /// An entry count was zero.
    ZeroEntries,
    /// An entry count was not a power of two.
    NotPowerOfTwo,
    /// An entry count exceeded its limit.
    TooLarge,
    /// The completion queue was smaller than the submission queue.
    CqTooSmall,
}

/// Validated byte offsets for one ring mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingLayout {
    /// Submission queue entries (power of two).
    pub sq_entries: u32,
    /// Completion queue entries (power of two).
    pub cq_entries: u32,
    /// Header offset (always zero today).
    pub header_offset: u64,
    /// Submission queue offset.
    pub sq_offset: u64,
    /// Completion queue offset.
    pub cq_offset: u64,
    /// Total mapping size in bytes.
    pub size: u64,
}

impl RingLayout {
    /// Validate `sq_entries` / `cq_entries` and compute the mapping layout.
    pub fn new(sq_entries: u32, cq_entries: u32) -> Result<Self, LayoutError> {
        if sq_entries == 0 || cq_entries == 0 {
            return Err(LayoutError::ZeroEntries);
        }
        if !sq_entries.is_power_of_two() || !cq_entries.is_power_of_two() {
            return Err(LayoutError::NotPowerOfTwo);
        }
        if sq_entries > MAX_SQ_ENTRIES || cq_entries > MAX_CQ_ENTRIES {
            return Err(LayoutError::TooLarge);
        }
        if cq_entries < sq_entries {
            return Err(LayoutError::CqTooSmall);
        }
        let sq_offset = HEADER_SIZE;
        let sq_bytes = round_up(sq_entries as u64 * SQE_SIZE as u64)?;
        let cq_offset = sq_offset
            .checked_add(sq_bytes)
            .ok_or(LayoutError::TooLarge)?;
        let cq_bytes = round_up(cq_entries as u64 * CQE_SIZE as u64)?;
        let size = cq_offset
            .checked_add(cq_bytes)
            .ok_or(LayoutError::TooLarge)?;
        Ok(Self {
            sq_entries,
            cq_entries,
            header_offset: 0,
            sq_offset,
            cq_offset,
            size,
        })
    }

    /// Mask for wrapping a submission index.
    pub const fn sq_mask(&self) -> u32 {
        self.sq_entries - 1
    }

    /// Mask for wrapping a completion index.
    pub const fn cq_mask(&self) -> u32 {
        self.cq_entries - 1
    }
}

/// Round `value` up to a 4 KiB page.
fn round_up(value: u64) -> Result<u64, LayoutError> {
    let page = 4096u64;
    value
        .checked_add(page - 1)
        .map(|value| value & !(page - 1))
        .ok_or(LayoutError::TooLarge)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_layout_is_page_aligned() {
        let layout = RingLayout::new(8, 16).expect("valid");
        assert_eq!(layout.header_offset, 0);
        assert_eq!(layout.sq_offset, 4096);
        assert_eq!(layout.sq_offset % 4096, 0);
        assert_eq!(layout.cq_offset % 4096, 0);
        assert_eq!(layout.size % 4096, 0);
        assert_eq!(layout.sq_mask(), 7);
        assert_eq!(layout.cq_mask(), 15);
    }

    #[test]
    fn rejects_invalid_geometry() {
        assert_eq!(RingLayout::new(0, 1), Err(LayoutError::ZeroEntries));
        assert_eq!(RingLayout::new(3, 8), Err(LayoutError::NotPowerOfTwo));
        assert_eq!(RingLayout::new(8192, 16384), Err(LayoutError::TooLarge));
        assert_eq!(RingLayout::new(16, 8), Err(LayoutError::CqTooSmall));
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
        #[test]
        fn layout_is_monotonic(sq in 1u32..=4096, cq in 1u32..=16384) {
            if sq.is_power_of_two() && cq.is_power_of_two() && cq >= sq {
                let layout = RingLayout::new(sq, cq).expect("valid");
                assert!(layout.sq_offset < layout.cq_offset);
                assert!(layout.cq_offset < layout.size);
            }
        }
    }
}
