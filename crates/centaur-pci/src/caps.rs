//! PCI capability-list walking, including MSI and MSI-X.
//!
//! Capability offsets are attacker/firmware controlled, so the walker bounds
//! every step to the configuration image and stops after 48 hops (the list can
//! be no longer than the 256-byte legacy image). A malformed list yields fewer
//! capabilities rather than a loop or an out-of-bounds read.

use crate::config::ConfigSpace;

/// Capability id: Message Signalled Interrupts.
pub const CAP_MSI: u8 = 0x05;
/// Capability id: MSI-X.
pub const CAP_MSIX: u8 = 0x11;
/// Capability id: vendor specific (virtio uses this for its modern transport).
pub const CAP_VENDOR: u8 = 0x09;
/// Capability id: PCI Express.
pub const CAP_PCIE: u8 = 0x10;

/// One entry in the capability list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    /// Capability id.
    pub id: u8,
    /// Byte offset in configuration space.
    pub offset: u8,
}

/// A bounded iterator over the capability list.
#[derive(Clone, Debug)]
pub struct CapabilityIter<'a> {
    config: ConfigSpace<'a>,
    next: Option<u8>,
    remaining: u8,
    /// Bit per configuration-space offset already visited (256 bits).
    visited: [u64; 4],
}

impl<'a> CapabilityIter<'a> {
    pub(crate) const MAX_HOPS: u8 = 48;

    pub(crate) fn new(config: ConfigSpace<'a>) -> Self {
        Self {
            config,
            next: config.capability_pointer(),
            remaining: Self::MAX_HOPS,
            visited: [0; 4],
        }
    }
}

impl Iterator for CapabilityIter<'_> {
    type Item = Capability;

    fn next(&mut self) -> Option<Self::Item> {
        let offset = self.next?;
        if self.remaining == 0 {
            self.next = None;
            return None;
        }
        self.remaining -= 1;
        let bytes = self.config.bytes();
        let index = offset as usize;
        if index < 0x40 || index + 2 > bytes.len() {
            self.next = None;
            return None;
        }
        let word = index / 64;
        let bit = 1u64 << (index % 64);
        if self.visited[word] & bit != 0 {
            // A cycle: report what we have and stop rather than spin.
            self.next = None;
            return None;
        }
        self.visited[word] |= bit;
        let id = bytes[index];
        let following = bytes[index + 1];
        // Offsets are not required to increase: firmware and QEMU commonly
        // place the vendor capabilities below the MSI-X capability. Only a
        // zero, out-of-range, or already-visited pointer ends the walk.
        self.next = if following < 0x40 || usize::from(following) + 2 > bytes.len() {
            None
        } else {
            Some(following)
        };
        Some(Capability { id, offset })
    }
}

/// The decoded MSI capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsiCapability {
    /// Capability offset.
    pub offset: u8,
    /// Message-control register.
    pub message_control: u16,
    /// Message address programmed into the capability.
    pub address: u64,
    /// Message data (the interrupt vector).
    pub data: u32,
    /// `true` when the capability uses a 64-bit address.
    pub address_64: bool,
    /// `true` when per-vector masking is implemented.
    pub per_vector_mask: bool,
}

impl MsiCapability {
    /// Parse the capability at `offset`.
    pub fn parse(config: ConfigSpace<'_>, offset: u8) -> Option<Self> {
        let base = offset as usize;
        if base + 10 > config.bytes().len() || config.u8_at(base) != CAP_MSI {
            return None;
        }
        let message_control = config.u16_at(base + 2);
        let address_64 = message_control & (1 << 7) != 0;
        let per_vector_mask = message_control & (1 << 8) != 0;
        let address_low = u64::from(config.u32_at(base + 4));
        let (address, data_offset) = if address_64 {
            let high = u64::from(config.u32_at(base + 8));
            (address_low | (high << 32), base + 12)
        } else {
            (address_low, base + 8)
        };
        let data = config.u32_at(data_offset);
        Some(Self {
            offset,
            message_control,
            address,
            data,
            address_64,
            per_vector_mask,
        })
    }

    /// `true` when MSI is enabled.
    pub const fn enabled(&self) -> bool {
        self.message_control & 1 != 0
    }

    /// The number of messages requested (1 << `multiple_message_capable`).
    pub const fn multiple_message_capable(&self) -> u8 {
        ((self.message_control >> 1) & 0x7) as u8
    }
}

/// The decoded MSI-X capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsiXCapability {
    /// Capability offset.
    pub offset: u8,
    /// Message-control register.
    pub message_control: u16,
    /// Number of table entries.
    pub table_size: u16,
    /// BAR index holding the MSI-X table (0..=5).
    pub table_bir: u8,
    /// Byte offset of the table inside that BAR.
    pub table_offset: u32,
    /// BAR index holding the pending-bit array.
    pub pba_bir: u8,
    /// Byte offset of the pending-bit array inside that BAR.
    pub pba_offset: u32,
}

impl MsiXCapability {
    /// Parse the capability at `offset`.
    pub fn parse(config: ConfigSpace<'_>, offset: u8) -> Option<Self> {
        let base = offset as usize;
        if base + 12 > config.bytes().len() || config.u8_at(base) != CAP_MSIX {
            return None;
        }
        let message_control = config.u16_at(base + 2);
        let table = config.u32_at(base + 4);
        let pba = config.u32_at(base + 8);
        let table_size = (message_control & 0x07FF).saturating_add(1);
        Some(Self {
            offset,
            message_control,
            table_size,
            table_bir: (table & 0x7) as u8,
            table_offset: table & !0x7,
            pba_bir: (pba & 0x7) as u8,
            pba_offset: pba & !0x7,
        })
    }

    /// `true` when MSI-X is enabled.
    pub const fn enabled(&self) -> bool {
        self.message_control & (1 << 15) != 0
    }

    /// `true` when the function mask is set.
    pub const fn function_masked(&self) -> bool {
        self.message_control & (1 << 14) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// Build a configuration image with a capability list and a status bit.
    fn image(capabilities: &[(u8, u8)]) -> Vec<u8> {
        let mut bytes = std::vec![0u8; 256];
        bytes[0..2].copy_from_slice(&0x1AF4u16.to_le_bytes());
        bytes[6..8].copy_from_slice(&(1u16 << 4).to_le_bytes());
        bytes[0x34] = 0x40;
        for (index, (id, offset)) in capabilities.iter().enumerate() {
            let at = *offset as usize;
            bytes[at] = *id;
            bytes[at + 1] = capabilities
                .get(index + 1)
                .map(|(_, next)| *next)
                .unwrap_or(0);
        }
        bytes
    }

    #[test]
    fn capability_walker_follows_the_list_and_stops() {
        let bytes = image(&[(CAP_PCIE, 0x40), (CAP_MSI, 0x50), (CAP_MSIX, 0x60)]);
        let config = ConfigSpace::new(&bytes);
        let ids: Vec<u8> = config.capabilities().map(|cap| cap.id).collect();
        assert_eq!(ids, std::vec![CAP_PCIE, CAP_MSI, CAP_MSIX]);
    }

    #[test]
    fn a_backwards_pointer_is_followed_but_a_cycle_terminates() {
        let mut bytes = image(&[(CAP_PCIE, 0x40), (CAP_VENDOR, 0x50)]);
        // Start at 0x50, then jump back to 0x40, then terminate.
        bytes[0x34] = 0x50;
        bytes[0x51] = 0x40;
        bytes[0x41] = 0;
        let config = ConfigSpace::new(&bytes);
        let ids: Vec<u8> = config.capabilities().map(|cap| cap.id).collect();
        assert_eq!(ids, std::vec![CAP_VENDOR, CAP_PCIE]);

        // A self-referential pointer must stop after one capability.
        let mut bytes = image(&[(CAP_PCIE, 0x40)]);
        bytes[0x41] = 0x40;
        let config = ConfigSpace::new(&bytes);
        assert_eq!(config.capabilities().count(), 1);
    }

    #[test]
    fn out_of_range_offsets_are_ignored() {
        let mut bytes = image(&[(CAP_PCIE, 0x40)]);
        bytes[0x41] = 0xFF; // points outside the 256-byte image
        let config = ConfigSpace::new(&bytes);
        assert_eq!(config.capabilities().count(), 1);
    }

    #[test]
    fn msi_and_msix_capabilities_decode_their_registers() {
        let mut bytes = image(&[(CAP_MSIX, 0x40), (CAP_MSI, 0x50)]);
        // MSI-X: 4 vectors, table in BAR 4 at 0x2000, PBA in BAR 4 at 0x3000.
        let msix = 0x40;
        bytes[msix + 2..msix + 4].copy_from_slice(&3u16.to_le_bytes());
        bytes[msix + 4..msix + 8].copy_from_slice(&0x2004u32.to_le_bytes());
        bytes[msix + 8..msix + 12].copy_from_slice(&0x3004u32.to_le_bytes());
        // MSI: 64-bit address, one vector, address 0xFEE01000, data 0x51.
        let msi = 0x50;
        bytes[msi + 2..msi + 4].copy_from_slice(&(1u16 << 7).to_le_bytes());
        bytes[msi + 4..msi + 8].copy_from_slice(&0xFEE0_1000u32.to_le_bytes());
        bytes[msi + 12..msi + 16].copy_from_slice(&0x51u32.to_le_bytes());

        let config = ConfigSpace::new(&bytes);
        let msix = config.msix().expect("MSI-X capability");
        assert_eq!(msix.table_size, 4);
        assert_eq!(msix.table_bir, 4);
        assert_eq!(msix.table_offset, 0x2000);
        assert_eq!(msix.pba_bir, 4);
        assert_eq!(msix.pba_offset, 0x3000);
        assert!(!msix.enabled());

        let msi = config.msi().expect("MSI capability");
        assert!(msi.address_64);
        assert_eq!(msi.address, 0xFEE0_1000);
        assert_eq!(msi.data, 0x51);
        assert_eq!(msi.multiple_message_capable(), 0);
        assert!(!msi.enabled());
    }

    #[test]
    fn absent_capabilities_return_none() {
        let bytes = image(&[(CAP_PCIE, 0x40)]);
        let config = ConfigSpace::new(&bytes);
        assert!(config.msi().is_none());
        assert!(config.msix().is_none());
    }
}
