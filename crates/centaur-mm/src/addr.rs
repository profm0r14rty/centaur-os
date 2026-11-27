//! Physical and virtual address newtypes.
//!
//! The kernel never passes raw integers around when the meaning of the number
//! matters. [`PhysAddr`] and [`VirtAddr`] prevent the two from being mixed up,
//! and [`VirtAddr`] rejects non-canonical values at construction time so a bad
//! pointer cannot reach the page tables.
//!
//! This crate implements four-level paging. A 48-bit virtual address is
//! canonical when bits 63..48 are a copy of bit 47; five-level paging
//! ("LA57") would widen that rule, so it is deliberately not accepted here.

/// Shift from bytes to 4 KiB frames.
pub const PAGE_SHIFT: u32 = 12;
/// Size of a base page / frame in bytes.
pub const PAGE_SIZE: u64 = 1 << PAGE_SHIFT;
/// Number of bytes in a 2 MiB large page.
pub const LARGE_PAGE_SIZE: u64 = 1 << 21;
/// Number of bytes in a 1 GiB huge page.
pub const HUGE_PAGE_SIZE: u64 = 1 << 30;
/// Highest physical address width supported by the page-table format (52 bits).
pub const MAX_PHYS_BITS: u32 = 52;
/// Exclusive end of the low user address range (the lower canonical half).
pub const USER_SPACE_END: u64 = 1 << 47;

/// A physical memory address.
///
/// Construction validates the 52-bit physical address limit; arithmetic is
/// checked so an overflow cannot silently wrap into a different frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PhysAddr(u64);

impl PhysAddr {
    /// A physical address of zero.
    pub const ZERO: Self = Self(0);

    /// Construct a physical address without validation.
    ///
    /// Prefer [`PhysAddr::try_new`] for values that come from hardware or
    /// arithmetic. This constructor exists for compile-time constants.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Construct a physical address, rejecting values outside 52 bits.
    pub const fn try_new(value: u64) -> Option<Self> {
        if value >> MAX_PHYS_BITS == 0 {
            Some(Self(value))
        } else {
            None
        }
    }

    /// Return the raw address.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Return `true` when the address is a multiple of `align`.
    ///
    /// `align` must be a power of two; a zero alignment is treated as
    /// unaligned.
    pub const fn is_aligned_to(self, align: u64) -> bool {
        align.is_power_of_two() && self.0 & (align - 1) == 0
    }

    /// Round down to a multiple of `align`.
    pub const fn align_down(self, align: u64) -> Self {
        debug_assert!(align.is_power_of_two() && align != 0);
        Self(self.0 & !(align - 1))
    }

    /// Round up to a multiple of `align`, or `None` on overflow.
    pub const fn align_up(self, align: u64) -> Option<Self> {
        if !align.is_power_of_two() || align == 0 {
            return None;
        }
        match self.0.checked_add(align - 1) {
            Some(value) => Some(Self(value & !(align - 1))),
            None => None,
        }
    }

    /// Add `delta`, returning `None` on overflow or an invalid address.
    pub const fn checked_add(self, delta: u64) -> Option<Self> {
        match self.0.checked_add(delta) {
            Some(value) => Self::try_new(value),
            None => None,
        }
    }

    /// Subtract `delta`, returning `None` on underflow.
    pub const fn checked_sub(self, delta: u64) -> Option<Self> {
        match self.0.checked_sub(delta) {
            Some(value) => Self::try_new(value),
            None => None,
        }
    }

    /// The 4 KiB frame number containing this address.
    pub const fn frame_number(self) -> u64 {
        self.0 >> PAGE_SHIFT
    }

    /// The address of the frame containing this address.
    pub const fn frame_base(self) -> Self {
        Self(self.0 & !(PAGE_SIZE - 1))
    }

    /// Build an address from a frame number, rejecting overflow.
    pub const fn from_frame(number: u64) -> Option<Self> {
        match number.checked_mul(PAGE_SIZE) {
            Some(value) => Self::try_new(value),
            None => None,
        }
    }
}

/// A canonical four-level x86-64 virtual address.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VirtAddr(u64);

impl VirtAddr {
    /// A virtual address of zero.
    pub const ZERO: Self = Self(0);

    /// Construct a virtual address without validation.
    ///
    /// Prefer [`VirtAddr::try_new`]; this exists for compile-time constants
    /// whose canonicality is checked by the kernel's boot self-test.
    pub const fn new_unchecked(value: u64) -> Self {
        Self(value)
    }

    /// Construct a canonical four-level virtual address.
    pub const fn try_new(value: u64) -> Option<Self> {
        if Self::is_canonical(value) {
            Some(Self(value))
        } else {
            None
        }
    }

    /// Return `true` when `value` is canonical for four-level paging.
    ///
    /// Bits 63..47 must all equal bit 47.
    pub const fn is_canonical(value: u64) -> bool {
        let upper = value >> 47;
        upper == 0 || upper == 0x1_FFFF
    }

    /// Return `true` when `value` is canonical for five-level paging.
    ///
    /// This is recorded for the future; the kernel does not enable LA57 yet.
    pub const fn is_canonical_la57(value: u64) -> bool {
        let upper = value >> 56;
        upper == 0 || upper == 0xFF
    }

    /// Return the raw address.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Return `true` when the address is a multiple of `align`.
    pub const fn is_aligned_to(self, align: u64) -> bool {
        align.is_power_of_two() && self.0 & (align - 1) == 0
    }

    /// Round down to a multiple of `align`.
    pub const fn align_down(self, align: u64) -> Self {
        debug_assert!(align.is_power_of_two() && align != 0);
        Self(self.0 & !(align - 1))
    }

    /// Round up to a multiple of `align`, or `None` on overflow.
    pub const fn align_up(self, align: u64) -> Option<Self> {
        if !align.is_power_of_two() || align == 0 {
            return None;
        }
        match self.0.checked_add(align - 1) {
            Some(value) => Self::try_new(value & !(align - 1)),
            None => None,
        }
    }

    /// Add `delta`, returning `None` when the result is non-canonical or wraps.
    pub const fn checked_add(self, delta: u64) -> Option<Self> {
        match self.0.checked_add(delta) {
            Some(value) => Self::try_new(value),
            None => None,
        }
    }

    /// Subtract `delta`, returning `None` on underflow.
    pub const fn checked_sub(self, delta: u64) -> Option<Self> {
        match self.0.checked_sub(delta) {
            Some(value) => Self::try_new(value),
            None => None,
        }
    }

    /// Return `true` when this address lies in the low (user) canonical half.
    pub const fn is_user(self) -> bool {
        self.0 < USER_SPACE_END
    }

    /// Four-level page-table indices, from the PML4 down to the page table.
    pub const fn indices(self) -> [usize; 4] {
        [
            ((self.0 >> 39) & 0x1FF) as usize,
            ((self.0 >> 30) & 0x1FF) as usize,
            ((self.0 >> 21) & 0x1FF) as usize,
            ((self.0 >> 12) & 0x1FF) as usize,
        ]
    }
}

/// A validated offset for the higher-half direct map (HHDM).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hhdm {
    offset: VirtAddr,
}

impl Hhdm {
    /// Build a direct-map handle from Limine's offset.
    ///
    /// The offset must be page aligned and adding it to a physical address must
    /// stay canonical; both are checked per translation.
    pub const fn new(offset: u64) -> Option<Self> {
        if offset & (PAGE_SIZE - 1) != 0 {
            return None;
        }
        match VirtAddr::try_new(offset) {
            Some(addr) => Some(Self { offset: addr }),
            None => None,
        }
    }

    /// The raw offset.
    pub const fn offset(self) -> u64 {
        self.offset.get()
    }

    /// Translate a physical address into its direct-map virtual address.
    pub const fn phys_to_virt(self, physical: PhysAddr) -> Option<VirtAddr> {
        self.offset.checked_add(physical.get())
    }

    /// Translate a direct-map virtual address back to physical.
    pub const fn virt_to_phys(self, virtual_address: VirtAddr) -> Option<PhysAddr> {
        match virtual_address.get().checked_sub(self.offset.get()) {
            Some(value) => PhysAddr::try_new(value),
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_rule_matches_four_level_paging() {
        assert!(VirtAddr::is_canonical(0));
        assert!(VirtAddr::is_canonical(0x0000_7FFF_FFFF_FFFF));
        assert!(VirtAddr::is_canonical(0xFFFF_8000_0000_0000));
        assert!(VirtAddr::is_canonical(0xFFFF_FFFF_FFFF_FFFF));
        assert!(!VirtAddr::is_canonical(0x0000_8000_0000_0000));
        assert!(!VirtAddr::is_canonical(0xFFFF_7FFF_FFFF_FFFF));
        assert!(!VirtAddr::is_canonical(0x0001_0000_0000_0000));
    }

    #[test]
    fn la57_rule_is_wider() {
        assert!(VirtAddr::is_canonical_la57(0x00FF_FFFF_FFFF_FFFF));
        assert!(!VirtAddr::is_canonical_la57(0x0100_0000_0000_0000));
        assert!(!VirtAddr::is_canonical(0x00FF_FFFF_FFFF_FFFF));
    }

    #[test]
    fn physical_address_limit_is_enforced() {
        assert!(PhysAddr::try_new((1 << MAX_PHYS_BITS) - 1).is_some());
        assert!(PhysAddr::try_new(1 << MAX_PHYS_BITS).is_none());
        assert_eq!(
            PhysAddr::new(0x1234).align_down(0x1000),
            PhysAddr::new(0x1000)
        );
        assert_eq!(
            PhysAddr::new(0x1001).align_up(0x1000),
            Some(PhysAddr::new(0x2000))
        );
    }

    #[test]
    fn hhdm_round_trips_and_rejects_non_direct_map_addresses() {
        let hhdm = Hhdm::new(0xFFFF_8000_0000_0000).unwrap();
        let physical = PhysAddr::new(0x1234_5000);
        let virt = hhdm.phys_to_virt(physical).unwrap();
        assert_eq!(virt.get(), 0xFFFF_8000_1234_5000);
        assert_eq!(hhdm.virt_to_phys(virt), Some(physical));
        assert_eq!(hhdm.virt_to_phys(VirtAddr::new_unchecked(0x1000)), None);
        assert!(Hhdm::new(0xFFFF_8000_0000_0001).is_none());
    }

    #[test]
    fn page_table_indices_are_extracted_from_the_right_bits() {
        let address = VirtAddr::try_new(0xFFFF_8000_1234_5678).unwrap();
        assert_eq!(address.indices(), [0x100, 0x0, 0x91, 0x145]);
        assert!(VirtAddr::try_new(0xFFFF_8000_1234_5000)
            .unwrap()
            .is_aligned_to(PAGE_SIZE));
    }
}
