//! PCI Express Memory-mapped Configuration space (MCFG) table parsing.

use crate::sdt::{SdtHeader, SDT_HEADER_LEN};
use crate::{has_signature, read_u16, read_u64, AcpiError};

/// Size of the reserved field between the header and the first entry.
const MCFG_RESERVED_LEN: usize = 8;
/// Size of one MCFG allocation entry.
pub const MCFG_ENTRY_LEN: usize = 16;

/// An MCFG configuration-space allocation entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McfgEntry {
    /// Physical base address of the ECAM region.
    pub base_address: u64,
    /// PCI segment group.
    pub pci_segment: u16,
    /// First bus number in the region.
    pub start_bus: u8,
    /// Last bus number in the region.
    pub end_bus: u8,
}

impl McfgEntry {
    /// Parse one 16-byte entry.
    pub fn parse(bytes: &[u8]) -> Result<Self, AcpiError> {
        if bytes.len() < MCFG_ENTRY_LEN {
            return Err(AcpiError::TooShort);
        }
        Ok(Self {
            base_address: read_u64(bytes, 0)?,
            pci_segment: read_u16(bytes, 8)?,
            start_bus: bytes[10],
            end_bus: bytes[11],
        })
    }
}

/// A validated MCFG table.
#[derive(Clone, Copy, Debug)]
pub struct Mcfg<'a> {
    entries: &'a [u8],
}

impl<'a> Mcfg<'a> {
    /// Parse and validate an MCFG table.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, AcpiError> {
        let header = SdtHeader::validate(bytes)?;
        if !has_signature(bytes, *b"MCFG") {
            return Err(AcpiError::BadSignature);
        }
        let start = SDT_HEADER_LEN + MCFG_RESERVED_LEN;
        if (header.length as usize) < start {
            return Err(AcpiError::BadLength);
        }
        let entries = &bytes[start..header.length as usize];
        if !entries.len().is_multiple_of(MCFG_ENTRY_LEN) {
            return Err(AcpiError::BadLength);
        }
        Ok(Self { entries })
    }

    /// Iterate over the allocation entries.
    pub fn entries(&self) -> McfgIter<'a> {
        McfgIter {
            entries: self.entries,
            offset: 0,
        }
    }

    /// Return the number of entries.
    pub fn len(&self) -> usize {
        self.entries.len() / MCFG_ENTRY_LEN
    }

    /// Return `true` when the table has no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Iterator over MCFG allocation entries.
#[derive(Clone, Debug)]
pub struct McfgIter<'a> {
    entries: &'a [u8],
    offset: usize,
}

impl Iterator for McfgIter<'_> {
    type Item = McfgEntry;

    fn next(&mut self) -> Option<McfgEntry> {
        let entry = self
            .entries
            .get(self.offset..self.offset + MCFG_ENTRY_LEN)?;
        self.offset += MCFG_ENTRY_LEN;
        McfgEntry::parse(entry).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn table(entries: &[[u8; MCFG_ENTRY_LEN]]) -> Vec<u8> {
        let mut body = std::vec![0u8; MCFG_RESERVED_LEN];
        for entry in entries {
            body.extend_from_slice(entry);
        }
        let length = SDT_HEADER_LEN + body.len();
        let mut bytes = std::vec![0u8; length];
        bytes[..4].copy_from_slice(b"MCFG");
        bytes[4..8].copy_from_slice(&(length as u32).to_le_bytes());
        bytes[8] = 1;
        bytes[36..].copy_from_slice(&body);
        let sum = crate::checksum(&bytes[..]);
        bytes[9] = 0u8.wrapping_sub(sum);
        bytes
    }

    fn entry(base: u64, segment: u16, start: u8, end: u8) -> [u8; MCFG_ENTRY_LEN] {
        let mut bytes = [0u8; MCFG_ENTRY_LEN];
        bytes[0..8].copy_from_slice(&base.to_le_bytes());
        bytes[8..10].copy_from_slice(&segment.to_le_bytes());
        bytes[10] = start;
        bytes[11] = end;
        bytes
    }

    #[test]
    fn mcfg_entries_are_iterated() {
        let bytes = table(&[
            entry(0xE000_0000, 0, 0, 0xFF),
            entry(0xE100_0000, 1, 0, 0x40),
        ]);
        let mcfg = Mcfg::parse(&bytes).expect("valid MCFG");
        assert_eq!(mcfg.len(), 2);
        assert!(!mcfg.is_empty());
        let entries: Vec<McfgEntry> = mcfg.entries().collect();
        assert_eq!(entries[0].base_address, 0xE000_0000);
        assert_eq!(entries[0].end_bus, 0xFF);
        assert_eq!(entries[1].pci_segment, 1);
        assert_eq!(entries[1].start_bus, 0);
    }

    #[test]
    fn empty_mcfg_is_valid() {
        let bytes = table(&[]);
        let mcfg = Mcfg::parse(&bytes).expect("valid MCFG");
        assert_eq!(mcfg.len(), 0);
        assert!(mcfg.is_empty());
        assert_eq!(mcfg.entries().count(), 0);
    }

    #[test]
    fn mcfg_rejects_truncated_entries_and_signature() {
        let mut bytes = table(&[entry(0xE000_0000, 0, 0, 0xFF)]);
        bytes.truncate(bytes.len() - 1);
        let length = bytes.len() as u32;
        bytes[4..8].copy_from_slice(&length.to_le_bytes());
        let sum = crate::checksum(&bytes[..]);
        bytes[9] = bytes[9].wrapping_sub(sum);
        assert_eq!(
            Mcfg::parse(&bytes).expect_err("truncated entry"),
            AcpiError::BadLength
        );

        let mut bytes = table(&[]);
        bytes[..4].copy_from_slice(b"FACP");
        let sum = crate::checksum(&bytes[..]);
        bytes[9] = bytes[9].wrapping_sub(sum);
        assert_eq!(
            Mcfg::parse(&bytes).expect_err("wrong signature"),
            AcpiError::BadSignature
        );
    }
}
