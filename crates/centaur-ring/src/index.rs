//! Free-running ring index arithmetic.

/// Number of entries between `head` and `tail`.
///
/// Indices wrap at `u32::MAX`; wrapping subtraction keeps the difference
/// correct across the wrap.
pub const fn used(head: u32, tail: u32) -> u32 {
    tail.wrapping_sub(head)
}

/// Free space in a queue with `capacity` slots.
pub const fn free(head: u32, tail: u32, capacity: u32) -> u32 {
    capacity.wrapping_sub(used(head, tail))
}

/// Slot index for a free-running index.
pub const fn slot(index: u32, mask: u32) -> u32 {
    index & mask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_correctly() {
        assert_eq!(used(0, 3), 3);
        assert_eq!(used(u32::MAX - 1, 1), 3);
        assert_eq!(free(0, 3, 8), 5);
        assert_eq!(slot(0, 7), 0);
        assert_eq!(slot(8, 7), 0);
        assert_eq!(slot(9, 7), 1);
        assert_eq!(slot(u32::MAX, 7), 7);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
        #[test]
        fn used_never_exceeds_capacity_for_valid_indices(
            head in 0u32..=u32::MAX,
            count in 0u32..=4096,
            capacity in proptest::sample::select(alloc::vec![1u32,2,4,8,16,32,64,128,256,512,1024,2048,4096]),
        ) {
            if count <= capacity {
                let tail = head.wrapping_add(count);
                assert_eq!(used(head, tail), count);
                assert_eq!(free(head, tail, capacity), capacity - count);
            }
        }
    }
}
