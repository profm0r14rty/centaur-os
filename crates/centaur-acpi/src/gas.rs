//! ACPI Generic Address Structure.

use crate::{read_u64, AcpiError};

/// An ACPI 2.0 Generic Address Structure (12 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GenericAddress {
    /// Address space id (0 = system memory, 1 = system I/O).
    pub address_space: u8,
    /// Register width in bits.
    pub bit_width: u8,
    /// Register bit offset.
    pub bit_offset: u8,
    /// Access size code (0 = undefined, 1 = byte, 2 = word, 3 = dword, 4 = qword).
    pub access_size: u8,
    /// Address in the selected address space.
    pub address: u64,
}

impl GenericAddress {
    /// Parse a GAS starting at `offset`.
    pub fn parse(bytes: &[u8], offset: usize) -> Result<Self, AcpiError> {
        let header = bytes.get(offset..offset + 12).ok_or(AcpiError::TooShort)?;
        Ok(Self {
            address_space: header[0],
            bit_width: header[1],
            bit_offset: header[2],
            access_size: header[3],
            address: read_u64(header, 4)?,
        })
    }

    /// Return `true` when the address points into system memory.
    pub const fn is_memory(&self) -> bool {
        self.address_space == 0
    }

    /// Return `true` when the address points into system I/O space.
    pub const fn is_io(&self) -> bool {
        self.address_space == 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gas_round_trips() {
        let mut bytes = [0u8; 12];
        bytes[0] = 0;
        bytes[1] = 64;
        bytes[2] = 0;
        bytes[3] = 4;
        bytes[4..12].copy_from_slice(&0xFED0_0000u64.to_le_bytes());
        let gas = GenericAddress::parse(&bytes, 0).expect("valid GAS");
        assert!(gas.is_memory());
        assert!(!gas.is_io());
        assert_eq!(gas.bit_width, 64);
        assert_eq!(gas.access_size, 4);
        assert_eq!(gas.address, 0xFED0_0000);
    }

    #[test]
    fn gas_is_bounds_checked() {
        let bytes = [0u8; 11];
        assert_eq!(
            GenericAddress::parse(&bytes, 0).expect_err("short"),
            AcpiError::TooShort
        );
    }
}
