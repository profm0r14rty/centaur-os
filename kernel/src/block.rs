//! The kernel's block-device registry.
//!
//! Phase 7 asks for storage without caring whether it is virtio-blk or NVMe.
//! Both drivers expose the same [`BlockDevice`](centaur_block::BlockDevice)
//! trait; this module records the devices that came up so future file systems
//! can enumerate them through one interface.

use centaur_block::BlockDevice;
use centaur_log::info;

use crate::{nvme, virtio_blk};

/// Every block device, in probe order.
pub fn devices() -> [Option<&'static dyn BlockDevice>; 2] {
    [virtio_blk::block_device(), nvme::block_device()]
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
