//! PCI addresses and the 4 KiB configuration-space view.
//!
//! A PCI function is identified by its segment, bus, device, and function
//! number. ECAM maps every function to a 4 KiB page; the legacy mechanism maps
//! a 256-byte image selected through `0xCF8`. [`ConfigSpace`] accepts either
//! image and bounds-checks every access, so a truncated dump can never panic.

use core::fmt;

use crate::caps::{self, CapabilityIter, MsiCapability, MsiXCapability};

/// Size of a PCI Express ECAM page for one function.
pub const PCI_CONFIG_SPACE_SIZE: usize = 4096;
/// Size of the configuration image reachable through the legacy `0xCF8` path.
pub const PCI_LEGACY_CONFIG_SIZE: usize = 256;
/// ECAM address space reserved for one bus.
pub const PCI_ECAM_BUS_SIZE: u64 = 1 << 20;

/// One MCFG allocation entry: the physical ECAM window for a bus range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EcamRegion {
    /// Physical base of the window.
    pub base_address: u64,
    /// PCI segment group.
    pub segment: u16,
    /// First bus described by this window.
    pub start_bus: u8,
    /// Last bus described by this window.
    pub end_bus: u8,
}

impl EcamRegion {
    /// Build a region, rejecting inverted bus ranges.
    pub const fn new(base_address: u64, segment: u16, start_bus: u8, end_bus: u8) -> Option<Self> {
        if start_bus > end_bus {
            None
        } else {
            Some(Self {
                base_address,
                segment,
                start_bus,
                end_bus,
            })
        }
    }

    /// Number of buses covered by the window.
    pub const fn bus_count(&self) -> u32 {
        (self.end_bus as u32) - (self.start_bus as u32) + 1
    }

    /// ECAM offset of `address` plus `register`, or `None` when the address is
    /// outside this region.
    pub fn offset(&self, address: Address, register: u16) -> Option<u64> {
        if address.segment != self.segment
            || address.bus < self.start_bus
            || address.bus > self.end_bus
        {
            return None;
        }
        if register as usize >= PCI_CONFIG_SPACE_SIZE {
            return None;
        }
        let bus = u64::from(address.bus - self.start_bus);
        let device = u64::from(address.device);
        let function = u64::from(address.function);
        Some((bus << 20) | (device << 15) | (function << 12) | u64::from(register))
    }
}

/// A PCI function address (`segment:bus:device.function`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Address {
    /// PCI segment group.
    pub segment: u16,
    /// Bus number.
    pub bus: u8,
    /// Device number (`0..=31`).
    pub device: u8,
    /// Function number (`0..=7`).
    pub function: u8,
}

impl Address {
    /// Construct an address, rejecting out-of-range device/function numbers.
    pub const fn new(segment: u16, bus: u8, device: u8, function: u8) -> Option<Self> {
        if device < 32 && function < 8 {
            Some(Self {
                segment,
                bus,
                device,
                function,
            })
        } else {
            None
        }
    }

    /// Decode the legacy `0xCF8` layout (bus 16:23, device 11:15, function 8:10).
    pub const fn from_bdf(bdf: u32) -> Option<Self> {
        let bus = ((bdf >> 16) & 0xFF) as u8;
        let device = ((bdf >> 11) & 0x1F) as u8;
        let function = ((bdf >> 8) & 0x07) as u8;
        Self::new(0, bus, device, function)
    }

    /// Encode into the legacy `0xCF8` layout (segment and upper bits omitted).
    pub const fn to_bdf(self) -> u32 {
        ((self.bus as u32) << 16) | ((self.device as u32) << 11) | ((self.function as u32) << 8)
    }

    /// The legacy `0xCF8` enable bit and address for `register`.
    pub const fn cf8(self, register: u8) -> u32 {
        0x8000_0000 | self.to_bdf() | (register as u32 & 0xFC)
    }

    /// Return the same function with a different bus number.
    pub const fn with_bus(self, bus: u8) -> Self {
        Self { bus, ..self }
    }

    /// `true` when this is function zero of a device.
    pub const fn is_function_zero(self) -> bool {
        self.function == 0
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02x}:{:02x}.{}", self.bus, self.device, self.function)
    }
}

/// The header layout selected by bits 6:0 of the header-type byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderKind {
    /// A normal endpoint (type 0).
    Endpoint,
    /// A PCI-to-PCI bridge (type 1).
    Bridge,
    /// A CardBus bridge (type 2).
    CardBus,
    /// Any other type; only the vendor/device/class fields are trusted.
    Other(u8),
}

impl HeaderKind {
    /// Decode the low seven bits of a header-type byte.
    pub const fn from_byte(header: u8) -> Self {
        match header & 0x7F {
            0 => HeaderKind::Endpoint,
            1 => HeaderKind::Bridge,
            2 => HeaderKind::CardBus,
            other => HeaderKind::Other(other),
        }
    }

    /// `true` for a PCI-to-PCI bridge.
    pub const fn is_bridge(self) -> bool {
        matches!(self, HeaderKind::Bridge)
    }
}

/// A read-only view of one function's configuration space.
///
/// The slice may be the 256-byte legacy image or the full 4 KiB ECAM page.
/// All reads are bounds-checked and return zero past the end, mirroring the
/// behaviour of a PCI read to an unimplemented register.
#[derive(Clone, Copy, Debug)]
pub struct ConfigSpace<'a> {
    bytes: &'a [u8],
}

impl<'a> ConfigSpace<'a> {
    /// Wrap a configuration-space image.
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    /// The underlying bytes.
    pub const fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    pub(crate) fn u8_at(&self, offset: usize) -> u8 {
        self.bytes.get(offset).copied().unwrap_or(0)
    }

    pub(crate) fn u16_at(&self, offset: usize) -> u16 {
        let low = u16::from(self.u8_at(offset));
        let high = u16::from(self.u8_at(offset + 1));
        low | (high << 8)
    }

    pub(crate) fn u32_at(&self, offset: usize) -> u32 {
        let low = u32::from(self.u16_at(offset));
        let high = u32::from(self.u16_at(offset + 2));
        low | (high << 16)
    }

    /// Vendor id (`0xFFFF` when the function is absent).
    pub fn vendor_id(&self) -> u16 {
        self.u16_at(0x00)
    }

    /// Device id.
    pub fn device_id(&self) -> u16 {
        self.u16_at(0x02)
    }

    /// Command register.
    pub fn command(&self) -> u16 {
        self.u16_at(0x04)
    }

    /// Status register.
    pub fn status(&self) -> u16 {
        self.u16_at(0x06)
    }

    /// Revision id.
    pub fn revision(&self) -> u8 {
        self.u8_at(0x08)
    }

    /// Programming interface.
    pub fn prog_if(&self) -> u8 {
        self.u8_at(0x09)
    }

    /// Sub-class code.
    pub fn subclass(&self) -> u8 {
        self.u8_at(0x0A)
    }

    /// Base class code.
    pub fn class(&self) -> u8 {
        self.u8_at(0x0B)
    }

    /// Cache-line size.
    pub fn cache_line(&self) -> u8 {
        self.u8_at(0x0C)
    }

    /// Latency timer.
    pub fn latency(&self) -> u8 {
        self.u8_at(0x0D)
    }

    /// Header-type byte (including the multifunction bit).
    pub fn header_type(&self) -> u8 {
        self.u8_at(0x0E)
    }

    /// The decoded header layout.
    pub fn header_kind(&self) -> HeaderKind {
        HeaderKind::from_byte(self.header_type())
    }

    /// `true` when bit 7 of the header type marks a multi-function device.
    pub fn multifunction(&self) -> bool {
        self.header_type() & 0x80 != 0
    }

    /// Interrupt line routing byte.
    pub fn interrupt_line(&self) -> u8 {
        self.u8_at(0x3C)
    }

    /// Interrupt pin (1 = INTA, 4 = INTD, 0 = none).
    pub fn interrupt_pin(&self) -> u8 {
        self.u8_at(0x3D)
    }

    /// Raw 32-bit BAR at `index` (`0..=5`).
    pub fn bar_raw(&self, index: usize) -> u32 {
        if index >= 6 {
            0
        } else {
            self.u32_at(0x10 + index * 4)
        }
    }

    /// Secondary bus number (bridges only).
    pub fn secondary_bus(&self) -> u8 {
        self.u8_at(0x19)
    }

    /// Subordinate bus number (bridges only).
    pub fn subordinate_bus(&self) -> u8 {
        self.u8_at(0x1A)
    }

    /// The capability-list head, when the status register advertises one.
    pub fn capability_pointer(&self) -> Option<u8> {
        if self.status() & (1 << 4) == 0 {
            return None;
        }
        let pointer = self.u8_at(0x34);
        if pointer < 0x40 || pointer as usize >= self.bytes.len() {
            None
        } else {
            Some(pointer)
        }
    }

    /// Iterate over the capability list with a hard bound against loops.
    pub fn capabilities(&self) -> CapabilityIter<'a> {
        CapabilityIter::new(*self)
    }

    /// Parse the MSI capability, if present.
    pub fn msi(&self) -> Option<MsiCapability> {
        let offset = self
            .capabilities()
            .find(|capability| capability.id == caps::CAP_MSI)?;
        MsiCapability::parse(*self, offset.offset)
    }

    /// Parse the MSI-X capability, if present.
    pub fn msix(&self) -> Option<MsiXCapability> {
        let offset = self
            .capabilities()
            .find(|capability| capability.id == caps::CAP_MSIX)?;
        MsiXCapability::parse(*self, offset.offset)
    }
}

/// `HeaderKind`, class, and identification, for logs and driver matching.
impl<'a> ConfigSpace<'a> {
    /// The 24-bit class code (`class << 16 | subclass << 8 | prog_if`).
    pub fn class_code(&self) -> u32 {
        (u32::from(self.class()) << 16)
            | (u32::from(self.subclass()) << 8)
            | u32::from(self.prog_if())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    fn space() -> std::vec::Vec<u8> {
        let mut bytes = std::vec![0u8; PCI_CONFIG_SPACE_SIZE];
        bytes[0..2].copy_from_slice(&0x8086u16.to_le_bytes());
        bytes[2..4].copy_from_slice(&0x2922u16.to_le_bytes());
        bytes[0x04..0x06].copy_from_slice(&0x0007u16.to_le_bytes());
        bytes[0x06..0x08].copy_from_slice(&0x0010u16.to_le_bytes());
        bytes[0x08] = 0x02;
        bytes[0x09] = 0x02;
        bytes[0x0A] = 0x06;
        bytes[0x0B] = 0x01;
        bytes[0x0E] = 0x00;
        bytes
    }

    #[test]
    fn address_round_trips_through_the_legacy_layout() {
        let address = Address::new(0, 0, 0x1F, 2).expect("valid address");
        assert_eq!(address.to_bdf(), 0x0000_FA00);
        assert_eq!(Address::from_bdf(address.to_bdf()), Some(address));
        assert_eq!(address.cf8(0x10), 0x8000_FA10);
        assert_eq!(address.to_string(), "00:1f.2");
    }

    #[test]
    fn invalid_device_and_function_numbers_are_rejected() {
        assert_eq!(Address::new(0, 0, 32, 0), None);
        assert_eq!(Address::new(0, 0, 0, 8), None);
        assert!(Address::new(0, 0, 31, 7).is_some());
    }

    #[test]
    fn ecam_offsets_follow_the_specification() {
        let region = EcamRegion::new(0xB000_0000, 0, 0, 255).expect("valid region");
        let address = Address::new(0, 0, 0x1F, 2).expect("valid address");
        assert_eq!(region.offset(address, 0x10), Some(0x000F_A010));
        assert_eq!(region.offset(address.with_bus(3), 0x00), Some(0x003F_A000));
        assert_eq!(region.offset(address, 0x1000), None);
        assert_eq!(region.bus_count(), 256);
    }

    #[test]
    fn ecam_rejects_addresses_outside_the_bus_range() {
        let region = EcamRegion::new(0, 0, 1, 2).expect("valid region");
        let address = Address::new(0, 0, 0, 0).expect("valid address");
        assert_eq!(region.offset(address, 0), None);
        assert_eq!(region.offset(address.with_bus(1), 0), Some(0));
        assert_eq!(region.offset(address.with_bus(2), 0), Some(1 << 20));
        assert_eq!(region.offset(address.with_bus(3), 0), None);
        assert_eq!(EcamRegion::new(0, 0, 4, 3), None);
    }

    #[test]
    fn config_space_decodes_identification_and_class() {
        let bytes = space();
        let config = ConfigSpace::new(&bytes);
        assert_eq!(config.vendor_id(), 0x8086);
        assert_eq!(config.device_id(), 0x2922);
        assert_eq!(config.command(), 0x0007);
        assert_eq!(config.status(), 0x0010);
        assert_eq!(config.class(), 1);
        assert_eq!(config.subclass(), 6);
        assert_eq!(config.prog_if(), 2);
        assert_eq!(config.class_code(), 0x0001_0602);
        assert_eq!(config.header_kind(), HeaderKind::Endpoint);
        assert!(config.capability_pointer().is_none());
    }

    #[test]
    fn truncated_dumps_read_as_zero_and_never_panic() {
        let bytes = [0x34u8, 0x12, 0x00];
        let config = ConfigSpace::new(&bytes);
        assert_eq!(config.vendor_id(), 0x1234);
        assert_eq!(config.device_id(), 0);
        assert_eq!(config.bar_raw(5), 0);
        assert_eq!(config.bar_raw(6), 0);
        assert_eq!(config.secondary_bus(), 0);
        assert_eq!(config.capability_pointer(), None);
    }

    #[test]
    fn bridge_header_exposes_secondary_and_subordinate_buses() {
        let mut bytes = space();
        bytes[0x0E] = 0x81;
        bytes[0x18] = 0x05;
        bytes[0x19] = 0x06;
        bytes[0x1A] = 0x0C;
        let config = ConfigSpace::new(&bytes);
        assert!(config.multifunction());
        assert_eq!(config.header_kind(), HeaderKind::Bridge);
        assert!(config.header_kind().is_bridge());
        assert_eq!(config.secondary_bus(), 6);
        assert_eq!(config.subordinate_bus(), 0x0C);
    }
}
