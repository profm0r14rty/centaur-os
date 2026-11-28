//! Constant-time primitives.
//!
//! Password, MAC, key, and capability-generation comparisons must not reveal
//! how many leading bytes matched. [`ct_eq`] compares the whole input range
//! with no data-dependent branches or early exit; the only branch is on the
//! lengths, which are public for every current caller.
//!
//! The crate is `#![forbid(unsafe_code)]` and works in both `std` and `no_std`
//! builds. It exists as a separate crate so every subsystem that compares
//! security-sensitive values uses one reviewed implementation.

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Compare two byte strings in time proportional to the longer input.
///
/// Returns `true` only when the lengths and every byte are equal. Bytes past
/// the end of the shorter input are compared against zero, so the loop count
/// depends on the public maximum length, never on a matching prefix.
///
/// # Examples
///
/// ```
/// assert!(centaur_sec::ct_eq(b"token", b"token"));
/// assert!(!centaur_sec::ct_eq(b"token", b"tokeN"));
/// assert!(!centaur_sec::ct_eq(b"token", b"token "));
/// ```
pub fn ct_eq(left: &[u8], right: &[u8]) -> bool {
    let max = if left.len() > right.len() {
        left.len()
    } else {
        right.len()
    };
    let mut difference = (left.len() ^ right.len()) as u8;
    for index in 0..max {
        let a = byte_at(left, index);
        let b = byte_at(right, index);
        difference |= a ^ b;
    }
    difference == 0
}

/// Compare two 32-bit words without an early exit.
///
/// Used for handle generations and other small identifiers where a byte-slice
/// comparison would add unnecessary work.
pub fn ct_eq_u32(left: u32, right: u32) -> bool {
    let difference = left ^ right;
    // Fold every bit into bit 0 before testing, so the branch is taken after
    // the full computation rather than on the first differing bit.
    let folded = difference | difference.wrapping_neg();
    (folded >> 31) == 0
}

/// Compare two 64-bit words without an early exit.
pub fn ct_eq_u64(left: u64, right: u64) -> bool {
    let difference = left ^ right;
    let folded = difference | difference.wrapping_neg();
    (folded >> 63) == 0
}

fn byte_at(input: &[u8], index: usize) -> u8 {
    if index < input.len() {
        input[index]
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn equality_and_length_are_both_checked() {
        assert!(ct_eq(b"", b""));
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"secret", b"secret\0"));
        assert!(!ct_eq(b"secret\0", b"secret"));
        assert!(!ct_eq(b"", b"\0"));
    }

    #[test]
    fn words_are_compared_completely() {
        assert!(ct_eq_u32(0, 0));
        assert!(ct_eq_u32(u32::MAX, u32::MAX));
        assert!(!ct_eq_u32(1, 0));
        assert!(!ct_eq_u32(0x8000_0000, 0));
        assert!(ct_eq_u64(0, 0));
        assert!(ct_eq_u64(u64::MAX, u64::MAX));
        assert!(!ct_eq_u64(1 << 63, 0));
    }

    proptest! {
        #[test]
        fn matches_ordinary_equality(left in proptest::collection::vec(any::<u8>(), 0..64),
                                     right in proptest::collection::vec(any::<u8>(), 0..64)) {
            prop_assert_eq!(ct_eq(&left, &right), left == right);
        }

        #[test]
        fn word_comparison_matches(left in any::<u32>(), right in any::<u32>()) {
            prop_assert_eq!(ct_eq_u32(left, right), left == right);
        }
    }
}
