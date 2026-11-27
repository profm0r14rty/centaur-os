//! Multiple APIC Description Table (MADT) parsing.

use crate::sdt::{SdtHeader, SDT_HEADER_LEN};
use crate::{has_signature, read_u16, read_u32, read_u64, AcpiError};

/// Local APIC address field offset inside the MADT body.
const LOCAL_APIC_ADDRESS_OFFSET: usize = SDT_HEADER_LEN;
/// Flags field offset inside the MADT body.
const FLAGS_OFFSET: usize = SDT_HEADER_LEN + 4;
/// First entry offset inside the MADT body.
const ENTRIES_OFFSET: usize = SDT_HEADER_LEN + 8;

/// A parsed MADT header together with its validated entry stream.
#[derive(Clone, Copy, Debug)]
pub struct Madt<'a> {
    /// Physical address of the local APIC registers.
    pub local_apic_address: u32,
    /// MADT flags (`PCAT_COMPAT` in bit 0).
    pub flags: u32,
    entries: &'a [u8],
}

impl<'a> Madt<'a> {
    /// Parse and validate a MADT.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, AcpiError> {
        let header = SdtHeader::validate(bytes)?;
        if !has_signature(bytes, *b"APIC") {
            return Err(AcpiError::BadSignature);
        }
        if (header.length as usize) < ENTRIES_OFFSET {
            return Err(AcpiError::BadLength);
        }
        let local_apic_address = read_u32(bytes, LOCAL_APIC_ADDRESS_OFFSET)?;
        let flags = read_u32(bytes, FLAGS_OFFSET)?;
        let entries = &bytes[ENTRIES_OFFSET..header.length as usize];
        // Validate every entry once so the iterator cannot fail mid-stream.
        let mut offset = 0;
        while offset < entries.len() {
            let entry_type = entries[offset];
            let length = *entries.get(offset + 1).ok_or(AcpiError::BadEntry)? as usize;
            if length < 2 || offset + length > entries.len() {
                return Err(AcpiError::BadEntry);
            }
            if let Err(error) = decode(entry_type, &entries[offset..offset + length]) {
                // Unknown entry types are preserved as opaque data; only
                // known types with impossible lengths are rejected.
                if error != AcpiError::Unsupported {
                    return Err(error);
                }
            }
            offset += length;
        }
        Ok(Self {
            local_apic_address,
            flags,
            entries,
        })
    }

    /// Iterate over the MADT entries.
    pub fn entries(&self) -> MadtIter<'a> {
        MadtIter {
            entries: self.entries,
            offset: 0,
        }
    }
}

/// Iterator over MADT entries.
#[derive(Clone, Debug)]
pub struct MadtIter<'a> {
    entries: &'a [u8],
    offset: usize,
}

impl<'a> Iterator for MadtIter<'a> {
    type Item = MadtEntry<'a>;

    fn next(&mut self) -> Option<MadtEntry<'a>> {
        if self.offset >= self.entries.len() {
            return None;
        }
        let entry_type = self.entries[self.offset];
        let length = *self.entries.get(self.offset + 1)? as usize;
        let data = self.entries.get(self.offset..self.offset + length)?;
        self.offset += length;
        Some(decode(entry_type, data).unwrap_or(MadtEntry::Unknown {
            type_: entry_type,
            data,
        }))
    }
}

/// One decoded MADT entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MadtEntry<'a> {
    /// Type 0: a processor local APIC.
    LocalApic {
        /// ACPI processor id.
        processor_id: u8,
        /// APIC id.
        apic_id: u8,
        /// Flags: bit 0 enabled, bit 1 online-capable.
        flags: u32,
    },
    /// Type 1: an I/O APIC.
    IoApic {
        /// I/O APIC id.
        id: u8,
        /// Physical base address of the I/O APIC registers.
        address: u32,
        /// First global system interrupt handled by this I/O APIC.
        gsi_base: u32,
    },
    /// Type 2: an interrupt source override.
    InterruptSourceOverride {
        /// Bus the source belongs to (0 = ISA).
        bus: u8,
        /// Bus-relative source IRQ.
        source: u8,
        /// Global system interrupt the source is wired to.
        gsi: u32,
        /// MPS INTI flags: bit 0 polarity (1 = active low), bit 1 trigger
        /// (1 = level).
        flags: u16,
    },
    /// Type 3: an NMI source.
    NmiSource {
        /// MPS INTI flags.
        flags: u16,
        /// Global system interrupt for the NMI.
        gsi: u32,
    },
    /// Type 4: a local APIC NMI connection.
    LocalApicNmi {
        /// ACPI processor id.
        processor_id: u8,
        /// MPS INTI flags.
        flags: u16,
        /// LINT pin (0 = LINT0, 1 = LINT1).
        lint: u8,
    },
    /// Type 5: a local APIC address override.
    LocalApicAddressOverride {
        /// 64-bit physical address of the local APIC registers.
        address: u64,
    },
    /// Type 9: a processor x2APIC.
    X2Apic {
        /// ACPI processor id.
        processor_id: u32,
        /// x2APIC id.
        apic_id: u32,
        /// Flags: bit 0 enabled, bit 1 online-capable.
        flags: u32,
    },
    /// Type 10: a local x2APIC NMI connection.
    X2ApicNmi {
        /// ACPI processor id.
        processor_id: u32,
        /// MPS INTI flags.
        flags: u16,
        /// LINT pin (0 = LINT0, 1 = LINT1).
        lint: u8,
    },
    /// An entry type this kernel does not decode.
    Unknown {
        /// Raw entry type.
        type_: u8,
        /// Raw entry bytes.
        data: &'a [u8],
    },
}

/// Decode one entry. Known types enforce their architectural length.
fn decode(entry_type: u8, data: &[u8]) -> Result<MadtEntry<'_>, AcpiError> {
    /// Reject a known entry whose length is below the architectural size.
    fn need(data: &[u8], minimum: usize) -> Result<(), AcpiError> {
        if data.len() < minimum {
            Err(AcpiError::BadEntry)
        } else {
            Ok(())
        }
    }

    match entry_type {
        0 => {
            need(data, 8)?;
            Ok(MadtEntry::LocalApic {
                processor_id: data[2],
                apic_id: data[3],
                flags: read_u32(data, 4)?,
            })
        }
        1 => {
            need(data, 12)?;
            Ok(MadtEntry::IoApic {
                id: data[2],
                address: read_u32(data, 4)?,
                gsi_base: read_u32(data, 8)?,
            })
        }
        2 => {
            need(data, 10)?;
            Ok(MadtEntry::InterruptSourceOverride {
                bus: data[2],
                source: data[3],
                gsi: read_u32(data, 4)?,
                flags: read_u16(data, 8)?,
            })
        }
        3 => {
            need(data, 8)?;
            Ok(MadtEntry::NmiSource {
                flags: read_u16(data, 2)?,
                gsi: read_u32(data, 4)?,
            })
        }
        4 => {
            need(data, 6)?;
            Ok(MadtEntry::LocalApicNmi {
                processor_id: data[2],
                flags: read_u16(data, 3)?,
                lint: data[5],
            })
        }
        5 => {
            need(data, 12)?;
            Ok(MadtEntry::LocalApicAddressOverride {
                address: read_u64(data, 4)?,
            })
        }
        9 => {
            need(data, 16)?;
            Ok(MadtEntry::X2Apic {
                processor_id: read_u32(data, 4)?,
                apic_id: read_u32(data, 8)?,
                flags: read_u32(data, 12)?,
            })
        }
        10 => {
            need(data, 12)?;
            Ok(MadtEntry::X2ApicNmi {
                flags: read_u16(data, 2)?,
                processor_id: read_u32(data, 4)?,
                lint: data[8],
            })
        }
        _ => Err(AcpiError::Unsupported),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn table(body: &[u8]) -> Vec<u8> {
        let length = SDT_HEADER_LEN + body.len();
        let mut bytes = std::vec![0u8; length];
        bytes[..4].copy_from_slice(b"APIC");
        bytes[4..8].copy_from_slice(&(length as u32).to_le_bytes());
        bytes[8] = 5;
        bytes[36..].copy_from_slice(body);
        let sum = crate::checksum(&bytes[..]);
        bytes[9] = 0u8.wrapping_sub(sum);
        bytes
    }

    fn header(local_apic: u32, flags: u32) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&local_apic.to_le_bytes());
        body.extend_from_slice(&flags.to_le_bytes());
        body
    }

    #[test]
    fn empty_madt_parses_header() {
        let body = header(0xFEE0_0000, 1);
        let bytes = table(&body);
        let madt = Madt::parse(&bytes).expect("valid MADT");
        assert_eq!(madt.local_apic_address, 0xFEE0_0000);
        assert_eq!(madt.flags, 1);
        assert_eq!(madt.entries().count(), 0);
    }

    #[test]
    fn all_supported_entry_types_decode() {
        let mut body = header(0xFEE0_0000, 0);

        let mut local = std::vec![0u8; 8];
        local[0] = 0;
        local[1] = 8;
        local[2] = 1; // processor id
        local[3] = 2; // apic id
        local[4..8].copy_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&local);

        let mut ioapic = std::vec![0u8; 12];
        ioapic[0] = 1;
        ioapic[1] = 12;
        ioapic[2] = 3;
        ioapic[4..8].copy_from_slice(&0xFEC0_0000u32.to_le_bytes());
        ioapic[8..12].copy_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&ioapic);

        let mut iso = std::vec![0u8; 10];
        iso[0] = 2;
        iso[1] = 10;
        iso[2] = 0;
        iso[3] = 4;
        iso[4..8].copy_from_slice(&9u32.to_le_bytes());
        iso[8..10].copy_from_slice(&0x000Du16.to_le_bytes());
        body.extend_from_slice(&iso);

        let mut nmi = std::vec![0u8; 8];
        nmi[0] = 3;
        nmi[1] = 8;
        nmi[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        nmi[4..8].copy_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&nmi);

        let mut lint = std::vec![0u8; 6];
        lint[0] = 4;
        lint[1] = 6;
        lint[2] = 0xFF;
        lint[3..5].copy_from_slice(&0x0005u16.to_le_bytes());
        lint[5] = 1;
        body.extend_from_slice(&lint);

        let mut zapic = std::vec![0u8; 12];
        zapic[0] = 5;
        zapic[1] = 12;
        zapic[4..12].copy_from_slice(&0xFEE0_0000u64.to_le_bytes());
        body.extend_from_slice(&zapic);

        let mut x2apic = std::vec![0u8; 16];
        x2apic[0] = 9;
        x2apic[1] = 16;
        x2apic[4..8].copy_from_slice(&1u32.to_le_bytes());
        x2apic[8..12].copy_from_slice(&2u32.to_le_bytes());
        x2apic[12..16].copy_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&x2apic);

        let mut x2nmi = std::vec![0u8; 12];
        x2nmi[0] = 10;
        x2nmi[1] = 12;
        x2nmi[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        x2nmi[4..8].copy_from_slice(&1u32.to_le_bytes());
        x2nmi[8] = 1;
        body.extend_from_slice(&x2nmi);

        let bytes = table(&body);
        let madt = Madt::parse(&bytes).expect("valid MADT");
        let entries: Vec<MadtEntry<'_>> = madt.entries().collect();
        assert_eq!(entries.len(), 8);
        assert_eq!(
            entries[0],
            MadtEntry::LocalApic {
                processor_id: 1,
                apic_id: 2,
                flags: 1
            }
        );
        assert_eq!(
            entries[1],
            MadtEntry::IoApic {
                id: 3,
                address: 0xFEC0_0000,
                gsi_base: 0
            }
        );
        assert_eq!(
            entries[2],
            MadtEntry::InterruptSourceOverride {
                bus: 0,
                source: 4,
                gsi: 9,
                flags: 0x0D
            }
        );
        assert_eq!(entries[3], MadtEntry::NmiSource { flags: 5, gsi: 1 });
        assert_eq!(
            entries[4],
            MadtEntry::LocalApicNmi {
                processor_id: 0xFF,
                flags: 5,
                lint: 1
            }
        );
        assert_eq!(
            entries[5],
            MadtEntry::LocalApicAddressOverride {
                address: 0xFEE0_0000
            }
        );
        assert_eq!(
            entries[6],
            MadtEntry::X2Apic {
                processor_id: 1,
                apic_id: 2,
                flags: 1
            }
        );
        assert_eq!(
            entries[7],
            MadtEntry::X2ApicNmi {
                processor_id: 1,
                flags: 5,
                lint: 1
            }
        );
    }

    #[test]
    fn unknown_entry_types_are_preserved() {
        let mut body = header(0xFEE0_0000, 0);
        body.extend_from_slice(&[0x7F, 2]);
        let bytes = table(&body);
        let madt = Madt::parse(&bytes).expect("valid MADT");
        match madt.entries().next().expect("one entry") {
            MadtEntry::Unknown { type_, data } => {
                assert_eq!(type_, 0x7F);
                assert_eq!(data, &[0x7F, 2]);
            }
            other => panic!("unexpected entry: {other:?}"),
        }
    }

    #[test]
    fn malformed_entries_are_rejected_at_parse_time() {
        // Entry length 1 is below the minimum of 2.
        let mut body = header(0xFEE0_0000, 0);
        body.extend_from_slice(&[0, 1]);
        let bytes = table(&body);
        assert_eq!(
            Madt::parse(&bytes).expect_err("bad entry"),
            AcpiError::BadEntry
        );

        // Entry claims more bytes than the table contains.
        let mut body = header(0xFEE0_0000, 0);
        body.extend_from_slice(&[0, 16, 0, 0]);
        let bytes = table(&body);
        assert_eq!(
            Madt::parse(&bytes).expect_err("truncated entry"),
            AcpiError::BadEntry
        );
    }

    #[test]
    fn wrong_signature_is_rejected() {
        let mut bytes = table(&header(0xFEE0_0000, 0));
        bytes[..4].copy_from_slice(b"FACP");
        let sum = crate::checksum(&bytes);
        bytes[9] = bytes[9].wrapping_sub(sum);
        assert_eq!(
            Madt::parse(&bytes).expect_err("wrong signature"),
            AcpiError::BadSignature
        );
    }
}
