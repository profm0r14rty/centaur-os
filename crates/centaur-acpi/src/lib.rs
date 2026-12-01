#![deny(missing_docs)]
//! ACPI static-table parsing for the Chiron kernel.
//!
//! The kernel uses ACPI tables only to discover platform hardware: the local
//! and I/O APICs, interrupt-source overrides, the HPET, PCIe configuration
//! windows, and the FADT's PM timer. There is deliberately no AML interpreter,
//! no namespace, and no runtime method execution.
//!
//! The single exception is [`aml::find_s5`]: a shape-matching scanner for the
//! `Name (_S5, Package { ... })` definition, needed to power the machine off.
//! It decodes one package and nothing else; devices that require `_CRS`/`_PRT`
//! evaluation still need a future AML subset.
//!
//! Every parser operates on a byte slice and validates signatures, lengths, and
//! the ACPI checksum before exposing fields. That makes the entire crate
//! host-testable with synthetic tables, which is how the unit tests exercise
//! malformed and truncated input.

#![no_std]

#[cfg(test)]
extern crate std;

pub mod aml;
pub mod fadt;
pub mod gas;
pub mod gsi;
pub mod hpet;
pub mod madt;
pub mod mcfg;
pub mod sdt;

pub use aml::{find_s5, SleepTypes};
pub use fadt::Fadt;
pub use gas::GenericAddress;
pub use gsi::{IoApic, IoApicSet, MAX_IOAPICS};
pub use hpet::Hpet;
pub use madt::{Madt, MadtEntry, MadtIter};
pub use mcfg::{Mcfg, McfgEntry, McfgIter};
pub use sdt::{Rsdp, SdtEntries, SdtHeader};

/// Errors returned by every parser in this crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpiError {
    /// The slice is shorter than the fixed structure.
    TooShort,
    /// A signature did not match the expected value.
    BadSignature,
    /// A length field is smaller than the fixed header or larger than the
    /// available bytes.
    BadLength,
    /// The ACPI checksum did not sum to zero.
    BadChecksum,
    /// An entry inside a table has an impossible size.
    BadEntry,
    /// A required field was zero or otherwise unusable.
    Unsupported,
}

impl core::fmt::Display for AcpiError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let text = match self {
            AcpiError::TooShort => "table too short",
            AcpiError::BadSignature => "bad signature",
            AcpiError::BadLength => "bad length",
            AcpiError::BadChecksum => "bad checksum",
            AcpiError::BadEntry => "bad entry",
            AcpiError::Unsupported => "unsupported table",
        };
        f.write_str(text)
    }
}

/// Sum all bytes with wrapping arithmetic.
pub fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte))
}

/// Return `true` when `bytes` has a valid ACPI checksum (sum == 0).
pub fn checksum_ok(bytes: &[u8]) -> bool {
    checksum(bytes) == 0
}

/// Read a little-endian `u16`, returning [`AcpiError::TooShort`] on truncation.
pub(crate) fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, AcpiError> {
    let slice = bytes.get(offset..offset + 2).ok_or(AcpiError::TooShort)?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

/// Read a little-endian `u32`, returning [`AcpiError::TooShort`] on truncation.
pub(crate) fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, AcpiError> {
    let slice = bytes.get(offset..offset + 4).ok_or(AcpiError::TooShort)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Read a little-endian `u64`, returning [`AcpiError::TooShort`] on truncation.
pub(crate) fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, AcpiError> {
    let slice = bytes.get(offset..offset + 8).ok_or(AcpiError::TooShort)?;
    let mut array = [0u8; 8];
    array.copy_from_slice(slice);
    Ok(u64::from_le_bytes(array))
}

/// A four-character ACPI signature.
pub type Signature = [u8; 4];

/// Return `true` when `bytes` starts with `signature`.
pub(crate) fn has_signature(bytes: &[u8], signature: Signature) -> bool {
    bytes.get(..4) == Some(&signature)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_helpers_detect_a_valid_sum() {
        let bytes = [1u8, 2, 3, 4];
        assert_eq!(checksum(&bytes), 10);
        assert!(!checksum_ok(&bytes));
        let mut bytes = [1u8, 2, 3, 4];
        bytes[0] = bytes[0].wrapping_sub(10);
        // 1 - 10 == 247, so the tuple sums to zero modulo 256.
        assert_eq!(bytes[0], 247);
        assert!(checksum_ok(&bytes));
    }

    #[test]
    fn little_endian_reads_are_bounds_checked() {
        let bytes = [0x34, 0x12, 0x78, 0x56, 0x34, 0x12];
        assert_eq!(read_u16(&bytes, 0), Ok(0x1234));
        assert_eq!(read_u32(&bytes, 0), Ok(0x5678_1234));
        assert_eq!(read_u16(&bytes, 5), Err(AcpiError::TooShort));
        assert_eq!(read_u64(&bytes, 0), Err(AcpiError::TooShort));
    }

    #[test]
    fn signature_check_is_exact() {
        assert!(has_signature(b"RSD PTR ", *b"RSD "));
        assert!(!has_signature(b"XSDT", *b"RSDT"));
        assert!(!has_signature(b"RS", *b"RSDT"));
    }

    #[test]
    fn short_error_is_rendered() {
        use core::fmt::Write;
        let mut text = [0u8; 32];
        struct Sink<'a>(&'a mut [u8], usize);
        impl Write for Sink<'_> {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                let end = self.1 + s.len();
                if end > self.0.len() {
                    return core::fmt::Result::Err(core::fmt::Error);
                }
                self.0[self.1..end].copy_from_slice(s.as_bytes());
                self.1 = end;
                Ok(())
            }
        }
        let written = {
            let mut sink = Sink(&mut text, 0);
            write!(&mut sink, "{}", AcpiError::BadChecksum).expect("fits");
            sink.1
        };
        assert_eq!(
            core::str::from_utf8(&text[..written]).expect("UTF-8"),
            "bad checksum"
        );
    }
}
