//! High Precision Event Timer (HPET) table parsing.

use crate::gas::GenericAddress;
use crate::sdt::{SdtHeader, SDT_HEADER_LEN};
use crate::{has_signature, read_u16, read_u32, AcpiError};

/// Length of an HPET table.
pub const HPET_TABLE_LEN: usize = 56;

/// The HPET description table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hpet {
    /// Event timer block id.
    pub event_timer_block_id: u32,
    /// Generic address of the HPET memory-mapped registers.
    pub base_address: GenericAddress,
    /// HPET number.
    pub hpet_number: u8,
    /// Minimum clock ticks that can be programmed without wraparound.
    pub minimum_tick: u16,
    /// Page protection and OEM attribute bits.
    pub page_protection: u8,
}

impl Hpet {
    /// Parse and validate an HPET table.
    pub fn parse(bytes: &[u8]) -> Result<Self, AcpiError> {
        let header = SdtHeader::validate(bytes)?;
        if !has_signature(bytes, *b"HPET") {
            return Err(AcpiError::BadSignature);
        }
        if (header.length as usize) < HPET_TABLE_LEN {
            return Err(AcpiError::BadLength);
        }
        Ok(Self {
            event_timer_block_id: read_u32(bytes, SDT_HEADER_LEN)?,
            base_address: GenericAddress::parse(bytes, SDT_HEADER_LEN + 4)?,
            hpet_number: bytes[SDT_HEADER_LEN + 16],
            minimum_tick: read_u16(bytes, SDT_HEADER_LEN + 17)?,
            page_protection: bytes[SDT_HEADER_LEN + 19],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn table(body: &[u8]) -> Vec<u8> {
        let length = SDT_HEADER_LEN + body.len();
        let mut bytes = std::vec![0u8; length];
        bytes[..4].copy_from_slice(b"HPET");
        bytes[4..8].copy_from_slice(&(length as u32).to_le_bytes());
        bytes[8] = 1;
        bytes[36..].copy_from_slice(body);
        let sum = crate::checksum(&bytes[..]);
        bytes[9] = 0u8.wrapping_sub(sum);
        bytes
    }

    #[test]
    fn hpet_table_decodes_base_address_and_timing_fields() {
        let mut body = std::vec![0u8; 20];
        body[0..4].copy_from_slice(&0x8086_A201u32.to_le_bytes());
        // GAS: memory space, 64 bits, access size 4, address 0xFED00000.
        body[4] = 0;
        body[5] = 64;
        body[6] = 0;
        body[7] = 4;
        body[8..16].copy_from_slice(&0xFED0_0000u64.to_le_bytes());
        body[16] = 1;
        body[17..19].copy_from_slice(&0x0055u16.to_le_bytes());
        body[19] = 0x80;
        let bytes = table(&body);
        let hpet = Hpet::parse(&bytes).expect("valid HPET");
        assert_eq!(hpet.event_timer_block_id, 0x8086_A201);
        assert_eq!(hpet.base_address.address, 0xFED0_0000);
        assert!(hpet.base_address.is_memory());
        assert_eq!(hpet.hpet_number, 1);
        assert_eq!(hpet.minimum_tick, 0x55);
        assert_eq!(hpet.page_protection, 0x80);
    }

    #[test]
    fn hpet_rejects_short_tables_and_bad_signatures() {
        let bytes = table(&[0u8; 20]);
        let mut wrong = bytes.clone();
        wrong[..4].copy_from_slice(b"FACP");
        let sum = crate::checksum(&wrong);
        wrong[9] = wrong[9].wrapping_sub(sum);
        assert_eq!(Hpet::parse(&wrong), Err(AcpiError::BadSignature));

        let mut short = table(&[0u8; 4]);
        short[4..8].copy_from_slice(&40u32.to_le_bytes());
        let sum = crate::checksum(&short);
        short[9] = short[9].wrapping_sub(sum);
        assert_eq!(Hpet::parse(&short), Err(AcpiError::BadLength));
    }
}
