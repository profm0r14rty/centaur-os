//! Human-readable PCI vendor and class names.
//!
//! The tables cover the devices a QEMU `q35` machine exposes plus the common
//! virtualisation vendors. Unknown ids fall back to a generic string so the boot
//! log is never missing a column.

/// Return a short vendor name for a PCI vendor id.
pub const fn vendor_name(vendor: u16) -> &'static str {
    match vendor {
        0x8086 => "Intel",
        0x1234 => "Bochs/QEMU",
        0x1AF4 => "Red Hat (virtio)",
        0x1B36 => "Red Hat (QEMU)",
        0x10DE => "NVIDIA",
        0x1002 => "AMD/ATI",
        0x1022 => "AMD",
        0x15AD => "VMware",
        0x1D0F => "Amazon",
        0x0B36 => "QEMU",
        0x1013 => "Cirrus",
        _ => "unknown",
    }
}

/// Return the base class name.
pub const fn class_name(class: u8) -> &'static str {
    match class {
        0x00 => "unclassified",
        0x01 => "mass-storage",
        0x02 => "network",
        0x03 => "display",
        0x04 => "multimedia",
        0x05 => "memory",
        0x06 => "bridge",
        0x07 => "simple-comm",
        0x08 => "base-system",
        0x09 => "input",
        0x0A => "docking",
        0x0B => "processor",
        0x0C => "serial-bus",
        0x0D => "wireless",
        0x0E => "intelligent-io",
        0x0F => "satellite",
        0x10 => "encryption",
        0x11 => "signal-processing",
        0x12 => "accelerator",
        0x40 => "co-processor",
        0xFF => "unassigned",
        _ => "other",
    }
}

/// Return the sub-class name for a class/sub-class pair.
pub const fn subclass_name(class: u8, subclass: u8) -> &'static str {
    match (class, subclass) {
        (0x01, 0x00) => "SCSI",
        (0x01, 0x01) => "IDE",
        (0x01, 0x05) => "ATA",
        (0x01, 0x06) => "SATA",
        (0x01, 0x08) => "NVMe",
        (0x01, 0x80) => "other-storage",
        (0x02, 0x00) => "ethernet",
        (0x02, 0x80) => "other-network",
        (0x03, 0x00) => "VGA",
        (0x03, 0x02) => "3D",
        (0x04, 0x01) => "audio",
        (0x04, 0x03) => "audio",
        (0x05, 0x00) => "RAM",
        (0x06, 0x00) => "host",
        (0x06, 0x01) => "ISA",
        (0x06, 0x04) => "PCI-PCI",
        (0x06, 0x80) => "other-bridge",
        (0x08, 0x00) => "PIC",
        (0x08, 0x01) => "DMA",
        (0x08, 0x02) => "timer",
        (0x08, 0x03) => "RTC",
        (0x08, 0x05) => "SMBus",
        (0x08, 0x06) => "other-system",
        (0x09, 0x00) => "keyboard",
        (0x09, 0x01) => "pen",
        (0x09, 0x02) => "mouse",
        (0x0C, 0x03) => "USB",
        (0x0C, 0x80) => "other-serial",
        (0x11, 0x01) => "audio",
        (0x40, 0x00) => "co-processor",
        (_, 0x00) => "standard",
        (_, 0x80) => "other",
        _ => "device",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn q35_devices_have_recognisable_names() {
        assert_eq!(vendor_name(0x8086), "Intel");
        assert_eq!(vendor_name(0x1AF4), "Red Hat (virtio)");
        assert_eq!(class_name(0x01), "mass-storage");
        assert_eq!(subclass_name(0x01, 0x06), "SATA");
        assert_eq!(subclass_name(0x01, 0x08), "NVMe");
        assert_eq!(subclass_name(0x06, 0x00), "host");
        assert_eq!(subclass_name(0x06, 0x01), "ISA");
        assert_eq!(subclass_name(0x03, 0x00), "VGA");
    }

    #[test]
    fn unknown_ids_have_a_stable_fallback() {
        assert_eq!(vendor_name(0xFFFF), "unknown");
        assert_eq!(class_name(0x77), "other");
        assert_eq!(subclass_name(0x77, 0x77), "device");
    }
}
