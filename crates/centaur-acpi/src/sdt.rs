//! RSDP, SDT header, and RSDT/XSDT traversal.

use crate::{checksum_ok, has_signature, read_u32, read_u64, AcpiError};

/// The 8-byte Root System Description Pointer signature.
pub const RSDP_SIGNATURE: [u8; 8] = *b"RSD PTR ";

/// Size of an ACPI 1.0 RSDP.
pub const RSDP_V1_LEN: usize = 20;
/// Size of an ACPI 2.0+ RSDP.
pub const RSDP_V2_LEN: usize = 36;
/// Size of a standard ACPI table header.
pub const SDT_HEADER_LEN: usize = 36;

/// The Root System Description Pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rsdp {
    /// ACPI revision (0 or 1 for ACPI 1.0, 2 for ACPI 2.0+).
    pub revision: u8,
    /// Physical address of the RSDT (always present).
    pub rsdt_address: u32,
    /// Physical address of the XSDT (ACPI 2.0+ only).
    pub xsdt_address: Option<u64>,
}

impl Rsdp {
    /// Parse and validate an RSDP.
    ///
    /// ACPI 1.0 has a 20-byte checksum; ACPI 2.0+ adds a 36-byte extended
    /// checksum. Both are checked when the revision advertises them.
    pub fn parse(bytes: &[u8]) -> Result<Self, AcpiError> {
        if bytes.len() < RSDP_V1_LEN {
            return Err(AcpiError::TooShort);
        }
        if bytes[..8] != RSDP_SIGNATURE {
            return Err(AcpiError::BadSignature);
        }
        if !checksum_ok(&bytes[..RSDP_V1_LEN]) {
            return Err(AcpiError::BadChecksum);
        }
        let revision = bytes[15];
        let rsdt_address = read_u32(bytes, 16)?;
        if revision >= 2 {
            if bytes.len() < RSDP_V2_LEN {
                return Err(AcpiError::TooShort);
            }
            if !checksum_ok(&bytes[..RSDP_V2_LEN]) {
                return Err(AcpiError::BadChecksum);
            }
            let xsdt_address = read_u64(bytes, 24)?;
            Ok(Self {
                revision,
                rsdt_address,
                xsdt_address: Some(xsdt_address),
            })
        } else {
            Ok(Self {
                revision,
                rsdt_address,
                xsdt_address: None,
            })
        }
    }

    /// Return the address of the table directory the firmware provides.
    ///
    /// Prefers the XSDT on ACPI 2.0+ systems, as required by the specification.
    pub fn root_table_address(&self) -> u64 {
        match self.xsdt_address {
            Some(address) if address != 0 => address,
            _ => self.rsdt_address as u64,
        }
    }

    /// Return `true` when the root table is an XSDT (64-bit entries).
    pub fn uses_xsdt(&self) -> bool {
        matches!(self.xsdt_address, Some(address) if address != 0)
    }
}

/// A standard ACPI System Description Table header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SdtHeader {
    /// Four-character table signature.
    pub signature: [u8; 4],
    /// Total table length in bytes, including this header.
    pub length: u32,
    /// Table revision.
    pub revision: u8,
    /// Table checksum byte.
    pub checksum: u8,
    /// OEM identifier.
    pub oem_id: [u8; 6],
    /// OEM table identifier.
    pub oem_table_id: [u8; 8],
    /// OEM revision.
    pub oem_revision: u32,
    /// Creator identifier.
    pub creator_id: [u8; 4],
    /// Creator revision.
    pub creator_revision: u32,
}

impl SdtHeader {
    /// Parse the fixed 36-byte header.
    pub fn parse(bytes: &[u8]) -> Result<Self, AcpiError> {
        if bytes.len() < SDT_HEADER_LEN {
            return Err(AcpiError::TooShort);
        }
        let length = read_u32(bytes, 4)?;
        if (length as usize) < SDT_HEADER_LEN {
            return Err(AcpiError::BadLength);
        }
        let mut signature = [0u8; 4];
        signature.copy_from_slice(&bytes[..4]);
        let mut oem_id = [0u8; 6];
        oem_id.copy_from_slice(&bytes[10..16]);
        let mut oem_table_id = [0u8; 8];
        oem_table_id.copy_from_slice(&bytes[16..24]);
        let mut creator_id = [0u8; 4];
        creator_id.copy_from_slice(&bytes[28..32]);
        Ok(Self {
            signature,
            length,
            revision: bytes[8],
            checksum: bytes[9],
            oem_id,
            oem_table_id,
            oem_revision: read_u32(bytes, 24)?,
            creator_id,
            creator_revision: read_u32(bytes, 32)?,
        })
    }

    /// Validate the table length and checksum against a byte slice.
    pub fn validate(bytes: &[u8]) -> Result<Self, AcpiError> {
        let header = Self::parse(bytes)?;
        let length = header.length as usize;
        let table = bytes.get(..length).ok_or(AcpiError::BadLength)?;
        if !checksum_ok(table) {
            return Err(AcpiError::BadChecksum);
        }
        Ok(header)
    }

    /// Return `true` when the signature matches `signature`.
    pub fn is(&self, signature: [u8; 4]) -> bool {
        self.signature == signature
    }
}

/// Iterator over the physical table addresses in an RSDT or XSDT.
#[derive(Clone, Debug)]
pub struct SdtEntries<'a> {
    bytes: &'a [u8],
    offset: usize,
    end: usize,
    extended: bool,
}

impl<'a> SdtEntries<'a> {
    /// Parse an RSDT (`extended == false`) or XSDT (`extended == true`).
    pub fn parse(bytes: &'a [u8], extended: bool) -> Result<Self, AcpiError> {
        let header = SdtHeader::validate(bytes)?;
        let expected = if extended { *b"XSDT" } else { *b"RSDT" };
        if !has_signature(bytes, expected) {
            return Err(AcpiError::BadSignature);
        }
        let entry_size = if extended { 8 } else { 4 };
        let body = header.length as usize - SDT_HEADER_LEN;
        if !body.is_multiple_of(entry_size) {
            return Err(AcpiError::BadLength);
        }
        Ok(Self {
            bytes,
            offset: SDT_HEADER_LEN,
            end: header.length as usize,
            extended,
        })
    }

    /// Table count derived from the validated length.
    pub fn len(&self) -> usize {
        let entry_size = if self.extended { 8 } else { 4 };
        (self.end - SDT_HEADER_LEN) / entry_size
    }

    /// Return `true` when the table directory has no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Iterator for SdtEntries<'_> {
    type Item = u64;

    fn next(&mut self) -> Option<u64> {
        if self.offset >= self.end {
            return None;
        }
        if self.extended {
            let value = read_u64(self.bytes, self.offset).ok()?;
            self.offset += 8;
            Some(value)
        } else {
            let value = read_u32(self.bytes, self.offset).ok()?;
            self.offset += 4;
            Some(value as u64)
        }
    }
}

/// Find a table by signature in a list of already-validated tables.
///
/// The kernel validates each table as it walks the root directory and then uses
/// this helper to pick the ones it needs.
pub fn find<'a>(
    mut tables: impl Iterator<Item = &'a [u8]>,
    signature: &[u8; 4],
) -> Option<&'a [u8]> {
    tables.find(|table| table.get(..4) == Some(signature))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// Build a table with a valid checksum.
    fn table(signature: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
        let length = SDT_HEADER_LEN + body.len();
        let mut bytes = std::vec![0u8; length];
        bytes[..4].copy_from_slice(signature);
        bytes[4..8].copy_from_slice(&(length as u32).to_le_bytes());
        bytes[8] = revision;
        bytes[10..16].copy_from_slice(b"CENTAU");
        bytes[16..24].copy_from_slice(b"CHIRON  ");
        bytes[36..].copy_from_slice(body);
        let sum = crate::checksum(&bytes[..]);
        bytes[9] = 0u8.wrapping_sub(sum);
        bytes
    }

    fn rsdp(revision: u8, rsdt: u32, xsdt: Option<u64>) -> Vec<u8> {
        let length = if revision >= 2 { 36 } else { 20 };
        let mut bytes = std::vec![0u8; length];
        bytes[..8].copy_from_slice(&RSDP_SIGNATURE);
        bytes[15] = revision;
        bytes[16..20].copy_from_slice(&rsdt.to_le_bytes());
        if let Some(xsdt) = xsdt {
            bytes[24..32].copy_from_slice(&xsdt.to_le_bytes());
        }
        // The ACPI checksum byte lives at offset 8. Fill the first 20-byte
        // checksum, then the extended 36-byte checksum for ACPI 2.0+.
        let sum = crate::checksum(&bytes[..20]);
        bytes[8] = 0u8.wrapping_sub(sum);
        if revision >= 2 {
            let sum = crate::checksum(&bytes[..36]);
            bytes[32] = bytes[32].wrapping_sub(sum);
        }
        bytes
    }

    #[test]
    fn rsdp_v1_parses_and_uses_rsdt() {
        let bytes = rsdp(0, 0x1234_5000, None);
        let parsed = Rsdp::parse(&bytes).expect("valid RSDP");
        assert_eq!(parsed.revision, 0);
        assert_eq!(parsed.rsdt_address, 0x1234_5000);
        assert_eq!(parsed.xsdt_address, None);
        assert!(!parsed.uses_xsdt());
        assert_eq!(parsed.root_table_address(), 0x1234_5000);
    }

    #[test]
    fn rsdp_v2_parses_and_prefers_xsdt() {
        let bytes = rsdp(2, 0x1234_5000, Some(0xFFFF_8000_0000_9000));
        let parsed = Rsdp::parse(&bytes).expect("valid RSDP");
        assert_eq!(parsed.revision, 2);
        assert!(parsed.uses_xsdt());
        assert_eq!(parsed.root_table_address(), 0xFFFF_8000_0000_9000);
    }

    #[test]
    fn rsdp_rejects_bad_signature_and_checksum() {
        let mut bytes = rsdp(0, 0x1000, None);
        bytes[0] ^= 0xFF;
        assert_eq!(Rsdp::parse(&bytes), Err(AcpiError::BadSignature));

        let mut bytes = rsdp(0, 0x1000, None);
        bytes[16] ^= 0x01;
        assert_eq!(Rsdp::parse(&bytes), Err(AcpiError::BadChecksum));
    }

    #[test]
    fn rsdp_rejects_truncated_v2() {
        let mut bytes = rsdp(2, 0x1000, Some(0x2000));
        bytes.truncate(20);
        assert_eq!(Rsdp::parse(&bytes), Err(AcpiError::TooShort));
    }

    #[test]
    fn sdt_header_round_trips_and_validates() {
        let bytes = table(b"FACP", 6, &[1, 2, 3, 4]);
        let header = SdtHeader::validate(&bytes).expect("valid table");
        assert_eq!(header.signature, *b"FACP");
        assert_eq!(header.length as usize, bytes.len());
        assert_eq!(header.revision, 6);
        assert_eq!(&header.oem_id, b"CENTAU");
        assert!(header.is(*b"FACP"));
    }

    #[test]
    fn sdt_header_rejects_bad_checksum_and_length() {
        let mut bytes = table(b"FACP", 6, &[1, 2, 3]);
        bytes[9] ^= 0xFF;
        assert_eq!(SdtHeader::validate(&bytes), Err(AcpiError::BadChecksum));

        let mut bytes = table(b"FACP", 6, &[]);
        bytes[4..8].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(SdtHeader::validate(&bytes), Err(AcpiError::BadLength));

        let mut bytes = table(b"FACP", 6, &[1, 2, 3]);
        bytes[4..8].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(SdtHeader::validate(&bytes), Err(AcpiError::BadLength));
    }

    #[test]
    fn rsdt_and_xsdt_entries_are_iterated_in_order() {
        let mut body = Vec::new();
        for value in [0x1000u32, 0x2000, 0x3000] {
            body.extend_from_slice(&value.to_le_bytes());
        }
        let rsdt = table(b"RSDT", 1, &body);
        let entries: Vec<u64> = SdtEntries::parse(&rsdt, false)
            .expect("valid RSDT")
            .collect();
        assert_eq!(entries, std::vec![0x1000, 0x2000, 0x3000]);

        let mut body = Vec::new();
        for value in [0x1_0000_0000u64, 0x2_0000_0000] {
            body.extend_from_slice(&value.to_le_bytes());
        }
        let xsdt = table(b"XSDT", 1, &body);
        let entries: Vec<u64> = SdtEntries::parse(&xsdt, true)
            .expect("valid XSDT")
            .collect();
        assert_eq!(entries, std::vec![0x1_0000_0000, 0x2_0000_0000]);
    }

    #[test]
    fn wrong_directory_signature_is_rejected() {
        let rsdt = table(b"RSDT", 1, &[]);
        assert_eq!(
            SdtEntries::parse(&rsdt, true).expect_err("XSDT expected"),
            AcpiError::BadSignature
        );
        let odd = table(b"RSDT", 1, &[0u8; 3]);
        assert_eq!(
            SdtEntries::parse(&odd, false).expect_err("unaligned body"),
            AcpiError::BadLength
        );
    }

    #[test]
    fn find_selects_the_requested_signature() {
        let a = table(b"APIC", 1, &[]);
        let b = table(b"HPET", 1, &[]);
        let tables = [a.as_slice(), b.as_slice()];
        let found = find(tables.iter().copied(), b"HPET").expect("HPET present");
        assert_eq!(found, b.as_slice());
        assert!(find(tables.iter().copied(), b"MCFG").is_none());
    }
}
