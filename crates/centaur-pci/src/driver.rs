//! A tiny driver registry keyed by PCI vendor/device/class.
//!
//! The registry is intentionally data-driven: a driver declares a
//! [`DeviceMatch`] and an `attach` callback, and the bus code walks the
//! enumerated devices once. Matching is by exact vendor/device plus optional
//! class fields, which is enough for the Phase 6 drivers and easy to unit-test
//! with a mock driver.

use alloc::vec::Vec;

use crate::config::{Address, HeaderKind};

/// The parts of a PCI function that driver matching and attach need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Index in the bus scan (stable for boot).
    pub index: usize,
    /// Bus/device/function address.
    pub address: Address,
    /// Vendor id.
    pub vendor_id: u16,
    /// Device id.
    pub device_id: u16,
    /// Base class.
    pub class: u8,
    /// Sub-class.
    pub subclass: u8,
    /// Programming interface.
    pub prog_if: u8,
    /// Revision id.
    pub revision: u8,
    /// Header layout.
    pub header: HeaderKind,
}

impl DeviceInfo {
    /// The 24-bit class code used in logs and match rules.
    pub const fn class_code(&self) -> u32 {
        (self.class as u32) << 16 | (self.subclass as u32) << 8 | self.prog_if as u32
    }
}

/// A predicate over [`DeviceInfo`] fields.
///
/// Every `Some` field must match. A rule with no fields matches any device;
/// that is useful for a fallback driver but dangerous for a real one, so the
/// registry reports the first matching driver in registration order and drivers
/// should register the most specific rule first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceMatch {
    /// Required vendor id.
    pub vendor: Option<u16>,
    /// Required device id.
    pub device: Option<u16>,
    /// Required base class.
    pub class: Option<u8>,
    /// Required sub-class.
    pub subclass: Option<u8>,
    /// Required programming interface.
    pub prog_if: Option<u8>,
}

impl DeviceMatch {
    /// Match an exact vendor and device id.
    pub const fn vendor_device(vendor: u16, device: u16) -> Self {
        Self {
            vendor: Some(vendor),
            device: Some(device),
            class: None,
            subclass: None,
            prog_if: None,
        }
    }

    /// Match a class and sub-class (used for class-code drivers such as NVMe).
    pub const fn class(vendor: u16, class: u8, subclass: u8) -> Self {
        Self {
            vendor: Some(vendor),
            device: None,
            class: Some(class),
            subclass: Some(subclass),
            prog_if: None,
        }
    }

    /// Restrict the match to a programming interface.
    pub const fn with_prog_if(mut self, prog_if: u8) -> Self {
        self.prog_if = Some(prog_if);
        self
    }

    /// `true` when `device` satisfies every field.
    pub fn matches(&self, device: &DeviceInfo) -> bool {
        self.vendor.is_none_or(|value| value == device.vendor_id)
            && self.device.is_none_or(|value| value == device.device_id)
            && self.class.is_none_or(|value| value == device.class)
            && self.subclass.is_none_or(|value| value == device.subclass)
            && self.prog_if.is_none_or(|value| value == device.prog_if)
    }
}

/// A driver that can be attached to a matching PCI function.
pub trait Driver: Send + Sync {
    /// A short name for logs and diagnostics.
    fn name(&self) -> &'static str;

    /// The devices this driver accepts.
    fn device_match(&self) -> DeviceMatch;

    /// Initialise the device. Returning `false` reports a probe failure; the
    /// bus code logs it and continues with the next device.
    fn attach(&self, device: &DeviceInfo) -> bool;
}

/// The result of a successful attach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attachment {
    /// Driver name.
    pub driver: &'static str,
    /// Device address.
    pub address: Address,
}

/// A registration-ordered collection of drivers.
pub struct DriverRegistry<'a> {
    drivers: Vec<&'a dyn Driver>,
}

impl<'a> DriverRegistry<'a> {
    /// Create an empty registry.
    pub const fn new() -> Self {
        Self {
            drivers: Vec::new(),
        }
    }

    /// Register a driver. Registration order is match priority.
    pub fn register(&mut self, driver: &'a dyn Driver) {
        self.drivers.push(driver);
    }

    /// Number of registered drivers.
    pub fn len(&self) -> usize {
        self.drivers.len()
    }

    /// `true` when no driver is registered.
    pub fn is_empty(&self) -> bool {
        self.drivers.is_empty()
    }

    /// Find the first driver that accepts `device`.
    pub fn find(&self, device: &DeviceInfo) -> Option<&'a dyn Driver> {
        self.drivers
            .iter()
            .copied()
            .find(|driver| driver.device_match().matches(device))
    }

    /// Attach one driver to every device.
    ///
    /// A driver that fails `attach` (for example a virtio driver offered a
    /// function with a different device id) does not stop later drivers from
    /// being tried. The returned vector records only successful attachments,
    /// which keeps the boot log honest about what actually bound.
    pub fn probe_all(&self, devices: &[DeviceInfo]) -> Vec<Attachment> {
        let mut attached = Vec::new();
        for device in devices {
            for driver in self.drivers.iter() {
                if !driver.device_match().matches(device) {
                    continue;
                }
                if driver.attach(device) {
                    attached.push(Attachment {
                        driver: driver.name(),
                        address: device.address,
                    });
                    break;
                }
            }
        }
        attached
    }
}

impl Default for DriverRegistry<'_> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    struct MockDriver {
        name: &'static str,
        rule: DeviceMatch,
        probes: AtomicUsize,
        succeeds: bool,
    }

    impl MockDriver {
        fn new(name: &'static str, rule: DeviceMatch, succeeds: bool) -> Self {
            Self {
                name,
                rule,
                probes: AtomicUsize::new(0),
                succeeds,
            }
        }
    }

    impl Driver for MockDriver {
        fn name(&self) -> &'static str {
            self.name
        }

        fn device_match(&self) -> DeviceMatch {
            self.rule
        }

        fn attach(&self, _device: &DeviceInfo) -> bool {
            self.probes.fetch_add(1, Ordering::Relaxed);
            self.succeeds
        }
    }

    fn device(index: usize, vendor: u16, device: u16, class: u8, subclass: u8) -> DeviceInfo {
        DeviceInfo {
            index,
            address: Address::new(0, 0, index as u8, 0).expect("address"),
            vendor_id: vendor,
            device_id: device,
            class,
            subclass,
            prog_if: 0,
            revision: 0,
            header: HeaderKind::Endpoint,
        }
    }

    #[test]
    fn precise_matches_win_over_class_matches() {
        let precise = MockDriver::new("precise", DeviceMatch::vendor_device(0x1AF4, 0x1042), true);
        let class = MockDriver::new("class", DeviceMatch::class(0x1AF4, 0x01, 0x00), true);
        let mut registry = DriverRegistry::new();
        registry.register(&precise);
        registry.register(&class);

        let virtio = device(0, 0x1AF4, 0x1042, 0x01, 0x00);
        assert_eq!(registry.find(&virtio).map(|d| d.name()), Some("precise"));
        assert_eq!(registry.probe_all(&[virtio]).len(), 1);
    }

    #[test]
    fn a_failed_attach_falls_through_to_the_next_match() {
        let broad = MockDriver::new("broad", DeviceMatch::vendor_device(0x1AF4, 0x1042), false);
        let net = MockDriver::new(
            "net",
            DeviceMatch {
                vendor: Some(0x1AF4),
                ..DeviceMatch::default()
            },
            true,
        );
        let mut registry = DriverRegistry::new();
        registry.register(&broad);
        registry.register(&net);
        assert_eq!(
            registry
                .probe_all(&[device(0, 0x1AF4, 0x1000, 0x02, 0x00)])
                .len(),
            1
        );
        assert_eq!(net.probes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn first_registration_wins_for_equal_rules() {
        let first = MockDriver::new("first", DeviceMatch::vendor_device(1, 2), true);
        let second = MockDriver::new("second", DeviceMatch::vendor_device(1, 2), true);
        let mut registry = DriverRegistry::new();
        registry.register(&first);
        registry.register(&second);
        assert_eq!(
            registry
                .find(&device(0, 1, 2, 0, 0))
                .map(|driver| driver.name()),
            Some("first")
        );
        assert_eq!(second.probes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn class_rules_and_prog_if_are_honoured() {
        let rule = DeviceMatch {
            vendor: None,
            device: None,
            class: Some(0x01),
            subclass: Some(0x08),
            prog_if: Some(0x02),
        };
        assert!(rule.matches(&DeviceInfo {
            prog_if: 2,
            ..device(0, 0, 0, 1, 8)
        }));
        assert!(!rule.matches(&DeviceInfo {
            prog_if: 1,
            ..device(0, 0, 0, 1, 8)
        }));
    }

    #[test]
    fn a_failed_probe_is_not_reported_as_attached() {
        let driver = MockDriver::new("failing", DeviceMatch::default(), false);
        let mut registry = DriverRegistry::new();
        registry.register(&driver);
        let attached = registry.probe_all(&[device(0, 1, 2, 0, 0)]);
        assert!(attached.is_empty());
        assert_eq!(driver.probes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn every_matching_device_is_probed() {
        let driver = MockDriver::new("all", DeviceMatch::default(), true);
        let mut registry = DriverRegistry::new();
        registry.register(&driver);
        let devices = [device(0, 1, 2, 0, 0), device(1, 3, 4, 0, 0)];
        let attached = registry.probe_all(&devices);
        assert_eq!(attached.len(), 2);
        assert_eq!(driver.probes.load(Ordering::Relaxed), 2);
    }
}
