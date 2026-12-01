//! x2APIC / xAPIC destination encoding.
//!
//! These are pure bit-packing helpers, split out so the "does this id fit?"
//! questions are host-tested instead of buried in MMIO writes. The 8-bit
//! limits are architectural: xAPIC and the I/O APIC redirection table can name
//! only APIC ids 0..=254 (`0xFF` is the broadcast id), while x2APIC's
//! interrupt-command register carries a full 32-bit destination.

/// The xAPIC/IOAPIC broadcast destination.
pub const BROADCAST_DESTINATION: u32 = 0xFF;

/// Pack an x2APIC interrupt-command register value.
///
/// The destination occupies bits 63..32, so every 32-bit x2APIC id survives.
pub const fn x2apic_icr(destination: u32, low: u32) -> u64 {
    ((destination as u64) << 32) | (low as u64)
}

/// Encode the high dword of an xAPIC `ICR` for `destination`.
///
/// Returns `None` when the id does not fit in 8 bits or is the broadcast id.
pub const fn xapic_icr_high(destination: u32) -> Option<u32> {
    if destination < BROADCAST_DESTINATION {
        Some(destination << 24)
    } else {
        None
    }
}

/// Encode an I/O APIC redirection entry destination.
///
/// The RTE has an 8-bit destination field. Ids above 254 cannot be targeted by
/// an I/O APIC without interrupt remapping.
pub const fn ioapic_destination(apic_id: u32) -> Option<u8> {
    if apic_id < BROADCAST_DESTINATION {
        Some(apic_id as u8)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x2apic_preserves_ids_above_255() {
        assert_eq!(x2apic_icr(0x1234_5678, 0x20), (0x1234_5678u64 << 32) | 0x20);
        assert_eq!(x2apic_icr(300, 0), 300 << 32);
        assert_eq!(x2apic_icr(0, 0xFFFF_FFFF), 0xFFFF_FFFF);
    }

    #[test]
    fn xapic_rejects_ids_that_do_not_fit() {
        assert_eq!(xapic_icr_high(1), Some(1 << 24));
        assert_eq!(xapic_icr_high(254), Some(254 << 24));
        assert_eq!(xapic_icr_high(255), None);
        assert_eq!(xapic_icr_high(300), None);
    }

    #[test]
    fn ioapic_destination_is_eight_bits() {
        assert_eq!(ioapic_destination(0), Some(0));
        assert_eq!(ioapic_destination(254), Some(254));
        assert_eq!(ioapic_destination(255), None);
        assert_eq!(ioapic_destination(256), None);
    }
}
