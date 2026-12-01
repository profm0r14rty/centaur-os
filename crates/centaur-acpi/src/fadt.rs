//! Fixed ACPI Description Table (FADT) parsing.
//!
//! Only the fields Phase 2 needs are decoded: the PM timer block, the FADT
//! flags, and the reset register. The DSDT/SSDT bodies are not interpreted.

use crate::gas::GenericAddress;
use crate::sdt::SdtHeader;
use crate::{has_signature, read_u32, AcpiError};

/// Minimum FADT length understood by this parser (ACPI 2.0 fields through the
/// reset register).
const FADT_MIN_LEN: usize = 129;

/// Offsets of the fields decoded by this module.
const PM1A_CONTROL_BLOCK_OFFSET: usize = 64;
const PM1B_CONTROL_BLOCK_OFFSET: usize = 68;
const PM_TIMER_BLOCK_OFFSET: usize = 76;
const DSDT_OFFSET: usize = 140;
const X_DSDT_OFFSET: usize = 148;
const CENTURY_OFFSET: usize = 108;
const FLAGS_OFFSET: usize = 112;
const RESET_REGISTER_OFFSET: usize = 116;
const RESET_VALUE_OFFSET: usize = 128;

/// The parts of the FADT used during boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fadt {
    /// I/O port of the fixed PM timer, or zero when absent.
    pub pm_timer_block: u32,
    /// I/O port of the PM1a control register (power management).
    pub pm1a_control_block: u32,
    /// I/O port of the PM1b control register, or zero when absent.
    pub pm1b_control_block: u32,
    /// CMOS register holding the century byte, or zero when unavailable.
    pub century_index: u8,
    /// FADT feature flags.
    pub flags: u32,
    /// Reset register.
    pub reset_register: GenericAddress,
    /// Value written to [`Fadt::reset_register`] to reset the machine.
    pub reset_value: u8,
    /// `TMR_VAL_EXT`: the PM timer is 32 bits wide rather than 24.
    pub pm_timer_32_bit: bool,
    /// Physical address of the DSDT (`X_DSDT` when present, else `DSDT`).
    ///
    /// The kernel reads the table only to scan for the `_S5` package; it never
    /// interprets the AML.
    pub dsdt_address: u64,
}

impl Fadt {
    /// Parse and validate a FADT.
    pub fn parse(bytes: &[u8]) -> Result<Self, AcpiError> {
        let header = SdtHeader::validate(bytes)?;
        if !has_signature(bytes, *b"FACP") {
            return Err(AcpiError::BadSignature);
        }
        if (header.length as usize) < FADT_MIN_LEN {
            return Err(AcpiError::BadLength);
        }
        let flags = read_u32(bytes, FLAGS_OFFSET)?;
        let mut dsdt_address = bytes
            .get(DSDT_OFFSET..DSDT_OFFSET + 4)
            .map(|raw| u64::from(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])))
            .unwrap_or(0);
        if let Ok(extended) = GenericAddress::parse(bytes, X_DSDT_OFFSET) {
            if extended.is_memory() && extended.address != 0 {
                dsdt_address = extended.address;
            }
        }
        Ok(Self {
            pm_timer_block: read_u32(bytes, PM_TIMER_BLOCK_OFFSET)?,
            pm1a_control_block: read_u32(bytes, PM1A_CONTROL_BLOCK_OFFSET)?,
            pm1b_control_block: read_u32(bytes, PM1B_CONTROL_BLOCK_OFFSET)?,
            century_index: bytes[CENTURY_OFFSET],
            flags,
            reset_register: GenericAddress::parse(bytes, RESET_REGISTER_OFFSET)?,
            reset_value: bytes[RESET_VALUE_OFFSET],
            pm_timer_32_bit: flags & (1 << 8) != 0,
            dsdt_address,
        })
    }
}

/// Return the FADT length constant (exposed for tests and table builders).
pub const fn minimum_length() -> usize {
    FADT_MIN_LEN
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdt::SDT_HEADER_LEN;
    use std::vec::Vec;

    fn table(body: &[u8]) -> Vec<u8> {
        let length = SDT_HEADER_LEN + body.len();
        let mut bytes = std::vec![0u8; length];
        bytes[..4].copy_from_slice(b"FACP");
        bytes[4..8].copy_from_slice(&(length as u32).to_le_bytes());
        bytes[8] = 6;
        bytes[36..].copy_from_slice(body);
        let sum = crate::checksum(&bytes[..]);
        bytes[9] = 0u8.wrapping_sub(sum);
        bytes
    }

    #[test]
    fn fadt_decodes_pm_timer_flags_and_reset_register() {
        let mut body = std::vec![0u8; FADT_MIN_LEN - SDT_HEADER_LEN];
        body[PM_TIMER_BLOCK_OFFSET - SDT_HEADER_LEN..PM_TIMER_BLOCK_OFFSET - SDT_HEADER_LEN + 4]
            .copy_from_slice(&0x0408u32.to_le_bytes());
        body[FLAGS_OFFSET - SDT_HEADER_LEN..FLAGS_OFFSET - SDT_HEADER_LEN + 4]
            .copy_from_slice(&(1u32 << 8).to_le_bytes());
        let reset = RESET_REGISTER_OFFSET - SDT_HEADER_LEN;
        body[reset] = 1; // system I/O
        body[reset + 1] = 8;
        body[reset + 3] = 1;
        body[reset + 4..reset + 8].copy_from_slice(&0x0CF9u32.to_le_bytes());
        body[PM1A_CONTROL_BLOCK_OFFSET - SDT_HEADER_LEN
            ..PM1A_CONTROL_BLOCK_OFFSET - SDT_HEADER_LEN + 4]
            .copy_from_slice(&0x0604u32.to_le_bytes());
        body[CENTURY_OFFSET - SDT_HEADER_LEN] = 0x32;
        body[RESET_VALUE_OFFSET - SDT_HEADER_LEN] = 0x06;

        let bytes = table(&body);
        let fadt = Fadt::parse(&bytes).expect("valid FADT");
        assert_eq!(fadt.pm_timer_block, 0x0408);
        assert_eq!(fadt.pm1a_control_block, 0x0604);
        assert_eq!(fadt.century_index, 0x32);
        assert!(fadt.pm_timer_32_bit);
        assert!(fadt.reset_register.is_io());
        assert_eq!(fadt.reset_register.address, 0x0CF9);
        assert_eq!(fadt.reset_value, 0x06);
    }

    #[test]
    fn fadt_rejects_short_tables() {
        let bytes = table(&[0u8; 8]);
        assert_eq!(Fadt::parse(&bytes), Err(AcpiError::BadLength));
    }

    #[test]
    fn fadt_prefers_the_extended_dsdt_address() {
        let mut body = std::vec![0u8; 124];
        body[DSDT_OFFSET - SDT_HEADER_LEN..DSDT_OFFSET - SDT_HEADER_LEN + 4]
            .copy_from_slice(&0x1234_0000u32.to_le_bytes());
        let gas = X_DSDT_OFFSET - SDT_HEADER_LEN;
        body[gas] = 0; // system memory
        body[gas + 1] = 64;
        body[gas + 3] = 4;
        body[gas + 4..gas + 12].copy_from_slice(&0x1_2345_6000u64.to_le_bytes());
        let fadt = Fadt::parse(&table(&body)).expect("valid FADT");
        assert_eq!(fadt.dsdt_address, 0x1_2345_6000);

        // A zero X_DSDT falls back to the 32-bit DSDT field.
        let mut body = std::vec![0u8; 124];
        body[DSDT_OFFSET - SDT_HEADER_LEN..DSDT_OFFSET - SDT_HEADER_LEN + 4]
            .copy_from_slice(&0x1234_0000u32.to_le_bytes());
        let fadt = Fadt::parse(&table(&body)).expect("valid FADT");
        assert_eq!(fadt.dsdt_address, 0x1234_0000);
    }

    #[test]
    fn fadt_offsets_are_documented_by_the_constant() {
        assert_eq!(minimum_length(), 129);
    }
}
