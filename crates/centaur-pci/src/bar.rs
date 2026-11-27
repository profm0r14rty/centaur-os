//! Base Address Register decoding and the probe-write-restore sizing rule.
//!
//! A BAR is sized by saving its current value, writing all ones, reading the
//! writable mask, and restoring the original value. This module performs the
//! arithmetic on the saved/mask values; the kernel performs the actual
//! configuration writes. A 64-bit BAR consumes the next BAR slot, and an I/O
//! BAR has three reserved low bits instead of four.

use core::fmt;

/// The kind of address window encoded by a BAR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarKind {
    /// A 32-bit memory window.
    Memory32,
    /// The low half of a 64-bit memory window.
    Memory64,
    /// An I/O port window.
    Io,
}

/// One decoded Base Address Register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    /// BAR index in configuration space (`0..=5`).
    pub index: usize,
    /// First address of the window.
    pub base: u64,
    /// Window size in bytes.
    pub size: u64,
    /// Encoding kind.
    pub kind: BarKind,
    /// Whether the window is prefetchable.
    pub prefetchable: bool,
}

impl Bar {
    /// The last byte of the window, or `None` when the arithmetic overflows.
    pub fn end(&self) -> Option<u64> {
        self.base.checked_add(self.size)
    }

    /// `true` when the window is memory mapped.
    pub const fn is_memory(&self) -> bool {
        !matches!(self.kind, BarKind::Io)
    }

    /// Decode a BAR from its original and probe-mask values.
    ///
    /// `high` is the adjacent BAR for a 64-bit window and is ignored otherwise.
    /// Returns `None` for a zero BAR, a reserved memory type, or a size that is
    /// not a power of two.
    pub fn decode(
        index: usize,
        original_low: u32,
        original_high: u32,
        mask_low: u32,
        mask_high: u32,
    ) -> Option<Self> {
        if index >= 6 || original_low == 0 {
            return None;
        }
        if original_low & 1 != 0 {
            let base = u64::from(original_low & !0x3);
            let size = size_from_mask(u64::from(mask_low & !0x3) | 0xFFFF_FFFF_0000_0000)?;
            return Some(Self {
                index,
                base,
                size,
                kind: BarKind::Io,
                prefetchable: false,
            });
        }

        let encoding = (original_low >> 1) & 0x3;
        let prefetchable = original_low & 0x8 != 0;
        match encoding {
            0 => {
                let base = u64::from(original_low & !0xF);
                let size = size_from_mask(u64::from(mask_low & !0xF) | 0xFFFF_FFFF_0000_0000)?;
                Some(Self {
                    index,
                    base,
                    size,
                    kind: BarKind::Memory32,
                    prefetchable,
                })
            }
            2 => {
                let base = u64::from(original_low & !0xF) | (u64::from(original_high) << 32);
                let mask = u64::from(mask_low & !0xF) | (u64::from(mask_high) << 32);
                let size = size_from_mask(mask)?;
                Some(Self {
                    index,
                    base,
                    size,
                    kind: BarKind::Memory64,
                    prefetchable,
                })
            }
            // Encoding 1 is reserved; encoding 3 is reserved for future use.
            _ => None,
        }
    }

    /// Number of BAR slots consumed by this window.
    pub const fn slots(&self) -> usize {
        match self.kind {
            BarKind::Memory64 => 2,
            _ => 1,
        }
    }

    /// `true` when `address` falls inside the window.
    pub fn contains(&self, address: u64) -> bool {
        self.end()
            .map(|end| address >= self.base && address < end)
            .unwrap_or(false)
    }
}

impl fmt::Display for Bar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            BarKind::Memory32 => "mem",
            BarKind::Memory64 => "mem64",
            BarKind::Io => "io",
        };
        write!(f, "{kind} {:#x}+{:#x}", self.base, self.size)
    }
}

/// Convert a probe mask into a window size.
///
/// The caller has already cleared the reserved low bits. A mask of all ones
/// describes an unimplemented BAR and yields `None`; a non-power-of-two result
/// is rejected because the hardware would not have produced it.
pub fn size_from_mask(mask: u64) -> Option<u64> {
    if mask == 0 || mask == u64::MAX {
        return None;
    }
    let size = (!mask).wrapping_add(1);
    if size == 0 || !size.is_power_of_two() {
        return None;
    }
    Some(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    #[test]
    fn sizes_come_from_the_inverted_probe_mask() {
        assert_eq!(size_from_mask(0xFFFF_FFFF_FFFF_F000), Some(0x1000));
        assert_eq!(size_from_mask(0xFFFF_FFFF_FFFF_0000), Some(0x1_0000));
        assert_eq!(size_from_mask(0xFFFF_FFFF_FF00_0000), Some(0x0100_0000));
        assert_eq!(size_from_mask(0xFFFF_FFFF_FFFF_FFF0), Some(0x10));
        assert_eq!(size_from_mask(0), None);
        assert_eq!(size_from_mask(u64::MAX), None);
        assert_eq!(size_from_mask(0xFFFF_FFFE), None);
    }

    #[test]
    fn memory_bar_keeps_its_alignment() {
        let bar = Bar::decode(0, 0xFEBC_0008, 0, 0xFFFF_F000, 0).expect("32-bit memory BAR");
        assert_eq!(bar.kind, BarKind::Memory32);
        assert_eq!(bar.base, 0xFEBC_0000);
        assert_eq!(bar.size, 0x1000);
        assert!(bar.prefetchable);
        assert_eq!(bar.slots(), 1);
        assert!(bar.contains(0xFEBC_0FFF));
        assert!(!bar.contains(0xFEBC_1000));
    }

    #[test]
    fn sixty_four_bit_bar_combines_both_slots() {
        let bar = Bar::decode(2, 0xFE00_0004, 0x0000_0001, 0xFF00_0000, 0xFFFF_FFFF)
            .expect("64-bit memory BAR");
        assert_eq!(bar.kind, BarKind::Memory64);
        assert_eq!(bar.base, 0x0000_0001_FE00_0000);
        assert_eq!(bar.size, 0x0100_0000);
        assert_eq!(bar.slots(), 2);
    }

    #[test]
    fn io_bar_uses_three_reserved_bits() {
        let bar = Bar::decode(4, 0x0000_C001, 0, 0xFFFF_FFFD, 0).expect("I/O BAR");
        assert_eq!(bar.kind, BarKind::Io);
        assert_eq!(bar.base, 0xC000);
        assert_eq!(bar.size, 0x4);
        assert!(!bar.is_memory());
    }

    #[test]
    fn zero_reserved_and_duplicate_64_bit_slots_are_ignored() {
        assert_eq!(Bar::decode(0, 0, 0, 0, 0), None);
        assert_eq!(Bar::decode(6, 0x1000, 0, 0xFFFF_F000, 0), None);
        assert_eq!(Bar::decode(1, 0x0000_0006, 0, 0xFFFF_FFF0, 0), None);
        // The high half of a 64-bit BAR decodes as a zero memory BAR, which the
        // kernel skips because it already consumed the slot.
        assert_eq!(Bar::decode(3, 0x0000_0000, 0, 0, 0), None);
    }

    #[test]
    fn display_is_human_readable() {
        let bar = Bar::decode(0, 0xFEBC_0008, 0, 0xFFFF_F000, 0).expect("BAR");
        assert_eq!(bar.to_string(), "mem 0xfebc0000+0x1000");
    }
}
