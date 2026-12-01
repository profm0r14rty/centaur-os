//! The kernel's block-device registry.
//!
//! Phase 7 asks for storage without caring whether it is virtio-blk or NVMe.
//! Both drivers expose the same [`BlockDevice`]
//! trait; this module records the devices that came up so future file systems
//! can enumerate them through one interface.

use centaur_block::BlockDevice;
use centaur_log::info;

use crate::{ahci, nvme, virtio_blk};

/// Every block device with its command-line name, in probe order.
pub fn named_devices() -> [Option<(&'static str, &'static dyn BlockDevice)>; 3] {
    [
        virtio_blk::block_device().map(|device| ("virtio", device)),
        nvme::block_device().map(|device| ("nvme", device)),
        ahci::block_device().map(|device| ("ahci", device)),
    ]
}

/// Every block device, in probe order.
pub fn devices() -> [Option<&'static dyn BlockDevice>; 3] {
    named_devices().map(|entry| entry.map(|(_, device)| device))
}

/// Log the block devices that came up and return how many exist.
pub fn init() -> usize {
    let mut count = 0;
    for device in devices().into_iter().flatten() {
        info!(
            target: "block",
            "{} blocks of {} bytes ({})",
            device.block_count(),
            device.block_size(),
            if device.block_size() == 512 { "512e" } else { "native" },
        );
        count += 1;
    }
    if count == 0 {
        info!(target: "block", "no block devices present");
    } else {
        crate::kprintln!("QTEST: block devices={count}");
    }
    count
}

/// The first block device, or `None` when storage is absent.
#[allow(dead_code)] // consumed by the Phase 7 file-system layer
pub fn primary() -> Option<&'static dyn BlockDevice> {
    devices().into_iter().flatten().next()
}

/// Select a block device by kernel-cmdline name.
///
/// The values are deliberately small and stable: `virtio`, `nvme`, and `ahci`
/// (alias `sata`). `disk` is accepted as an alias for virtio-blk because that is
/// the common QEMU default.
pub fn by_name(name: &str) -> Option<&'static dyn BlockDevice> {
    match name {
        "virtio" | "virtio-blk" | "disk" => virtio_blk::block_device(),
        "nvme" => nvme::block_device(),
        "ahci" | "sata" => ahci::block_device(),
        _ => None,
    }
}
