//! PCI and PCI Express configuration-space decoding for the Chiron kernel.
//!
//! The kernel discovers PCIe configuration space through the ACPI MCFG table
//! (ECAM) and falls back to the legacy `0xCF8`/`0xCFC` port pair when no MCFG
//! exists. Both paths produce the same [`ConfigSpace`] byte view, so everything
//! that interprets those bytes lives here and is unit-tested on the host with
//! recorded configuration-space dumps.
//!
//! The crate deliberately contains no MMIO or port I/O: the kernel supplies the
//! bytes. That keeps the enumeration, BAR-sizing, capability-list, and
//! driver-matching logic free of `unsafe` and testable without QEMU.
//!
//! See `docs/adr/0012-pcie-ecam.md`.

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod bar;
pub mod caps;
pub mod config;
pub mod driver;
pub mod ids;

pub use bar::{Bar, BarKind};
pub use caps::{Capability, CapabilityIter, MsiCapability, MsiXCapability};
pub use config::{
    Address, ConfigSpace, EcamRegion, HeaderKind, PCI_CONFIG_SPACE_SIZE, PCI_ECAM_BUS_SIZE,
};
pub use driver::{DeviceInfo, DeviceMatch, Driver, DriverRegistry};
pub use ids::{class_name, subclass_name, vendor_name};
