//! 32-bit TCP sequence numbers.
//!
//! Sequence numbers wrap, so `Seq` deliberately does not implement `Ord`.
//! Comparison goes through [`Seq::diff`], which interprets the modular
//! difference as a signed distance; windows are clamped to 1 GiB so the sign is
//! always unambiguous.

/// A TCP sequence number.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Seq(pub u32);

/// Largest window any code in this crate will advertise or accept.
pub const MAX_WINDOW: u32 = 1 << 30;

impl Seq {
    /// The sequence number zero.
    pub const ZERO: Self = Self(0);

    /// Add `n` modulo 2^32.
    pub const fn add(self, n: u32) -> Self {
        Self(self.0.wrapping_add(n))
    }

    /// Subtract `n` modulo 2^32.
    pub const fn sub(self, n: u32) -> Self {
        Self(self.0.wrapping_sub(n))
    }

    /// The signed distance `self - other`.
    pub const fn diff(self, other: Self) -> i32 {
        self.0.wrapping_sub(other.0) as i32
    }

    /// Whether `self` is strictly before `other`.
    pub const fn before(self, other: Self) -> bool {
        self.diff(other) < 0
    }

    /// Whether `self` is strictly after `other`.
    pub const fn after(self, other: Self) -> bool {
        self.diff(other) > 0
    }

    /// Whether `self` is before or equal to `other`.
    pub const fn leq(self, other: Self) -> bool {
        self.diff(other) <= 0
    }

    /// Whether `self` lies in `[base, base + length)`, clamped to
    /// [`MAX_WINDOW`].
    pub fn in_window(self, base: Self, length: u32) -> bool {
        let distance = i64::from(self.diff(base));
        distance >= 0 && distance < i64::from(length.min(MAX_WINDOW))
    }
}

impl core::fmt::Display for Seq {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_matches_modular_arithmetic() {
        assert_eq!(Seq(u32::MAX).add(1), Seq(0));
        assert_eq!(Seq(0).sub(1), Seq(u32::MAX));
        assert_eq!(Seq(10).diff(Seq(4)), 6);
        assert_eq!(Seq(4).diff(Seq(10)), -6);
        assert_eq!(Seq(0).diff(Seq(u32::MAX)), 1);
    }

    #[test]
    fn ordering_uses_the_short_arc() {
        assert!(Seq(5).before(Seq(6)));
        assert!(Seq(6).after(Seq(5)));
        assert!(!Seq(5).before(Seq(5)));
        assert!(Seq(5).leq(Seq(5)));
        assert!(Seq(0).before(Seq(1)));
        assert!(Seq(u32::MAX).before(Seq(0)));
    }

    #[test]
    fn window_edges_are_inclusive_and_bounded() {
        let base = Seq(100);
        assert!(base.in_window(base, 10));
        assert!(Seq(109).in_window(base, 10));
        assert!(!Seq(110).in_window(base, 10));
        assert!(!Seq(99).in_window(base, 10));
        assert!(!Seq(100).in_window(base, 0));
        // A window at the wrap point must not overflow.
        let base = Seq(u32::MAX - 2);
        assert!(Seq(1).in_window(base, 10));
    }

    proptest::proptest! {
        #[test]
        fn diff_is_the_reduced_mathematical_difference(a: u32, b: u32) {
            let difference = i64::from(a) - i64::from(b);
            let reduced = if difference > i64::from(i32::MAX) {
                difference - (1i64 << 32)
            } else if difference < i64::from(i32::MIN) {
                difference + (1i64 << 32)
            } else {
                difference
            };
            proptest::prop_assert_eq!(i64::from(Seq(a).diff(Seq(b))), reduced);
        }

        #[test]
        fn before_is_asymmetric(a: u32, b: u32) {
            if a != b {
                proptest::prop_assert_ne!(Seq(a).before(Seq(b)), Seq(b).before(Seq(a)));
            }
        }
    }
}
