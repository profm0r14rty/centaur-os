//! Modern virtio-pci transport and split virtqueues.
//!
//! A virtio 1.0+ PCI function exposes four capability-described regions:
//! common configuration, notification, ISR status, and device configuration.
//! [`Transport`] discovers and maps them; [`VirtQueue`] owns one split queue's
//! three DMA rings and implements the descriptor free list, available-ring
//! publication, and used-ring consumption.
//!
//! Memory ordering follows the specification: descriptors and buffers are
//! written first, then the available index is published with a release fence,
//! then the notify doorbell is rung. Completion is signalled by an interrupt;
//! the consumer observes the used index under an acquire fence.

use alloc::vec::Vec;

use centaur_log::{info, warn};
use centaur_pci::ConfigSpace;
use centaur_virtio::{
    Descriptor, Features, QueueLayout, UsedElem, DESC_F_NEXT, STATUS_ACKNOWLEDGE, STATUS_DRIVER,
    STATUS_DRIVER_OK, STATUS_FEATURES_OK,
};

use crate::cpu;
use crate::dma::DmaBuffer;
use crate::mmio::{self, CacheType, IoMapping};
use crate::pci::{self, Device};

/// virtio-pci vendor-specific capability id.
const CAP_VENDOR: u8 = 0x09;
/// Common configuration capability type.
const CFG_COMMON: u8 = 1;
/// Notification capability type.
const CFG_NOTIFY: u8 = 2;
/// ISR status capability type.
const CFG_ISR: u8 = 3;
/// Device-specific configuration capability type.
const CFG_DEVICE: u8 = 4;

/// Common configuration offsets.
pub const COMMON_DEVICE_FEATURE_SELECT: u32 = 0x00;
/// Device feature bits.
pub const COMMON_DEVICE_FEATURE: u32 = 0x04;
/// Driver feature select.
pub const COMMON_DRIVER_FEATURE_SELECT: u32 = 0x08;
/// Driver feature bits.
pub const COMMON_DRIVER_FEATURE: u32 = 0x0C;
/// MSI-X vector for device configuration changes.
pub const COMMON_MSIX_CONFIG: u32 = 0x10;
/// Number of virtqueues.
pub const COMMON_NUM_QUEUES: u32 = 0x12;
/// Device status.
pub const COMMON_DEVICE_STATUS: u32 = 0x14;
/// Queue selector.
pub const COMMON_QUEUE_SELECT: u32 = 0x16;
/// Selected queue's maximum size.
pub const COMMON_QUEUE_SIZE: u32 = 0x18;
/// Selected queue's MSI-X vector.
pub const COMMON_QUEUE_MSIX_VECTOR: u32 = 0x1A;
/// Queue enable.
pub const COMMON_QUEUE_ENABLE: u32 = 0x1C;
/// Notification offset for the selected queue.
pub const COMMON_QUEUE_NOTIFY_OFF: u32 = 0x1E;
/// Selected queue's descriptor table address.
pub const COMMON_QUEUE_DESC: u32 = 0x20;
/// Selected queue's available ring address.
pub const COMMON_QUEUE_DRIVER: u32 = 0x28;
/// Selected queue's used ring address.
pub const COMMON_QUEUE_DEVICE: u32 = 0x30;

/// One capability-described MMIO region.
#[derive(Debug)]
pub struct Region {
    /// Virtual base address.
    pub base: u64,
    /// Region length in bytes.
    pub length: u32,
    /// Owns the mapping; the address above stays valid while this lives.
    _mapping: IoMapping,
}

impl Region {
    /// Read a 8-bit register.
    pub fn read8(&self, offset: u32) -> u8 {
        mmio::read8(self.base + u64::from(offset))
    }

    /// Read a 16-bit register.
    pub fn read16(&self, offset: u32) -> u16 {
        mmio::read16(self.base + u64::from(offset))
    }

    /// Read a 32-bit register.
    pub fn read32(&self, offset: u32) -> u32 {
        mmio::read32(self.base + u64::from(offset))
    }

    /// Read a 64-bit register.
    pub fn read64(&self, offset: u32) -> u64 {
        mmio::read64(self.base + u64::from(offset))
    }

    /// Write a 8-bit register.
    pub fn write8(&self, offset: u32, value: u8) {
        mmio::write8(self.base + u64::from(offset), value);
    }

    /// Write a 16-bit register.
    pub fn write16(&self, offset: u32, value: u16) {
        mmio::write16(self.base + u64::from(offset), value);
    }

    /// Write a 32-bit register.
    pub fn write32(&self, offset: u32, value: u32) {
        mmio::write32(self.base + u64::from(offset), value);
    }

    /// Write a 64-bit register.
    pub fn write64(&self, offset: u32, value: u64) {
        mmio::write64(self.base + u64::from(offset), value);
    }
}

/// A parsed virtio PCI capability.
#[derive(Clone, Copy, Debug)]
struct VirtioCapability {
    cfg_type: u8,
    bar: u8,
    offset: u32,
    length: u32,
    notify_multiplier: u32,
}

/// The discovered transport regions of one virtio PCI function.
#[derive(Debug)]
pub struct Transport {
    /// Common configuration region.
    pub common: Region,
    /// Notification region.
    pub notify: Region,
    /// ISR status region.
    pub isr: Region,
    /// Device-specific configuration region.
    pub device_config: Option<Region>,
    /// Notification offset multiplier.
    pub notify_multiplier: u32,
}

impl Transport {
    /// Discover and map the modern transport regions of `device`.
    pub fn discover(device: &Device) -> Option<Self> {
        let config = pci::config_space(device.info.address);
        let space = ConfigSpace::new(&config);
        let mut capabilities = Vec::new();
        for capability in space.capabilities() {
            if capability.id != CAP_VENDOR {
                continue;
            }
            let at = usize::from(capability.offset);
            let length = config.get(at + 2).copied().unwrap_or(0);
            if length < 16 {
                continue;
            }
            let cfg_type = config.get(at + 3).copied().unwrap_or(0);
            let bar = config.get(at + 4).copied().unwrap_or(0xFF);
            let offset = u32::from_le_bytes([
                config[at + 8],
                config[at + 9],
                config[at + 10],
                config[at + 11],
            ]);
            let region_length = u32::from_le_bytes([
                config[at + 12],
                config[at + 13],
                config[at + 14],
                config[at + 15],
            ]);
            let notify_multiplier = if length >= 20 {
                u32::from_le_bytes([
                    config[at + 16],
                    config[at + 17],
                    config[at + 18],
                    config[at + 19],
                ])
            } else {
                0
            };
            capabilities.push(VirtioCapability {
                cfg_type,
                bar,
                offset,
                length: region_length,
                notify_multiplier,
            });
        }

        let map = |wanted: u8| -> Option<Region> {
            let capability = capabilities
                .iter()
                .find(|capability| capability.cfg_type == wanted)?;
            let bar = device
                .bars
                .get(usize::from(capability.bar))
                .copied()
                .flatten()?;
            if !bar.is_memory() {
                return None;
            }
            let physical = bar.base.checked_add(u64::from(capability.offset))?;
            let mapping =
                mmio::ioremap(physical, u64::from(capability.length), CacheType::Uncached)?;
            Some(Region {
                base: mapping.base(),
                length: capability.length,
                _mapping: mapping,
            })
        };

        let common = map(CFG_COMMON)?;
        let notify = map(CFG_NOTIFY)?;
        let isr = map(CFG_ISR)?;
        let device_config = map(CFG_DEVICE);
        let notify_multiplier = capabilities
            .iter()
            .find(|capability| capability.cfg_type == CFG_NOTIFY)
            .map(|capability| capability.notify_multiplier)
            .unwrap_or(0);
        if common.length < 0x38 {
            warn!(
                target: "virtio",
                "common configuration region is too short ({:#x})",
                common.length
            );
            return None;
        }
        info!(
            target: "virtio",
            "transport: common {:#x} notify {:#x} isr {:#x} device {:?} multiplier {}",
            common.base,
            notify.base,
            isr.base,
            device_config.as_ref().map(|region| region.base),
            notify_multiplier,
        );
        Some(Self {
            common,
            notify,
            isr,
            device_config,
            notify_multiplier,
        })
    }

    /// Device status byte.
    pub fn status(&self) -> u8 {
        self.common.read8(COMMON_DEVICE_STATUS)
    }

    /// Write the device status byte.
    pub fn set_status(&self, status: u8) {
        self.common.write8(COMMON_DEVICE_STATUS, status);
    }

    /// Add bits to the device status.
    pub fn status_add(&self, bits: u8) {
        self.set_status(self.status() | bits);
    }

    /// Reset the device and wait for the reset to complete.
    pub fn reset(&self) -> bool {
        self.set_status(0);
        for _ in 0..100_000 {
            if self.status() == 0 {
                return true;
            }
            cpu::io_wait();
        }
        false
    }

    /// Read the 64-bit device feature set.
    pub fn device_features(&self) -> Features {
        self.common.write32(COMMON_DEVICE_FEATURE_SELECT, 0);
        let low = self.common.read32(COMMON_DEVICE_FEATURE);
        self.common.write32(COMMON_DEVICE_FEATURE_SELECT, 1);
        let high = self.common.read32(COMMON_DEVICE_FEATURE);
        Features(u64::from(low) | (u64::from(high) << 32))
    }

    /// Program the driver feature bits.
    pub fn set_driver_features(&self, features: Features) {
        self.common.write32(COMMON_DRIVER_FEATURE_SELECT, 0);
        self.common.write32(COMMON_DRIVER_FEATURE, features.low());
        self.common.write32(COMMON_DRIVER_FEATURE_SELECT, 1);
        self.common.write32(COMMON_DRIVER_FEATURE, features.high());
    }

    /// Number of virtqueues.
    pub fn num_queues(&self) -> u16 {
        self.common.read16(COMMON_NUM_QUEUES)
    }

    /// Select a virtqueue for the queue registers.
    pub fn select_queue(&self, index: u16) {
        self.common.write16(COMMON_QUEUE_SELECT, index);
    }

    /// Maximum size of the selected queue.
    pub fn queue_size(&self) -> u16 {
        self.common.read16(COMMON_QUEUE_SIZE)
    }

    /// Program the selected queue's size (must be a power of two).
    pub fn set_queue_size(&self, size: u16) {
        self.common.write16(COMMON_QUEUE_SIZE, size);
    }

    /// Program the selected queue's MSI-X vector.
    pub fn set_queue_msix_vector(&self, vector: u16) {
        self.common.write16(COMMON_QUEUE_MSIX_VECTOR, vector);
    }

    /// Program the device-configuration MSI-X vector.
    pub fn set_config_msix_vector(&self, vector: u16) {
        self.common.write16(COMMON_MSIX_CONFIG, vector);
    }

    /// Enable the selected queue.
    pub fn enable_queue(&self) {
        self.common.write16(COMMON_QUEUE_ENABLE, 1);
    }

    /// Notification offset of the selected queue.
    pub fn queue_notify_offset(&self) -> u16 {
        self.common.read16(COMMON_QUEUE_NOTIFY_OFF)
    }

    /// Program the selected queue's ring addresses.
    pub fn set_queue_addresses(&self, desc: u64, avail: u64, used: u64) {
        self.common.write64(COMMON_QUEUE_DESC, desc);
        self.common.write64(COMMON_QUEUE_DRIVER, avail);
        self.common.write64(COMMON_QUEUE_DEVICE, used);
    }

    /// Ring the notification doorbell for a queue.
    pub fn notify(&self, queue_index: u16, notify_offset: u16) {
        let offset = u64::from(notify_offset) * u64::from(self.notify_multiplier);
        mmio::write_fence();
        mmio::write16(self.notify.base + offset, queue_index);
    }

    /// Read a 64-bit device-configuration field.
    pub fn config_u64(&self, offset: u32) -> Option<u64> {
        let region = self.device_config.as_ref()?;
        if offset + 8 > region.length {
            return None;
        }
        Some(region.read64(offset))
    }
}

/// One split virtqueue with its three DMA rings.
pub struct VirtQueue {
    size: u16,
    descriptors: DmaBuffer,
    available: DmaBuffer,
    used: DmaBuffer,
    free_head: u16,
    free_count: u16,
    last_used: u16,
}

impl VirtQueue {
    /// Allocate the three rings for a queue of `size` descriptors.
    pub fn new(size: u16) -> Option<Self> {
        let layout = QueueLayout::new(size)?;
        let descriptors = DmaBuffer::alloc(layout.desc_bytes)?;
        let available = DmaBuffer::alloc(layout.avail_bytes)?;
        let used = DmaBuffer::alloc(layout.used_bytes)?;
        let mut queue = Self {
            size,
            descriptors,
            available,
            used,
            free_head: 0,
            free_count: size,
            last_used: 0,
        };
        for index in 0..size {
            let next = if index + 1 == size {
                u16::MAX
            } else {
                index + 1
            };
            queue.write_descriptor(index, Descriptor::new(0, 0, 0, next));
        }
        Some(queue)
    }

    /// Physical address of the descriptor table.
    pub fn descriptor_physical(&self) -> u64 {
        self.descriptors.physical()
    }

    /// Physical address of the available ring.
    pub fn available_physical(&self) -> u64 {
        self.available.physical()
    }

    /// Physical address of the used ring.
    pub fn used_physical(&self) -> u64 {
        self.used.physical()
    }

    fn descriptor_address(&self, index: u16) -> u64 {
        self.descriptors.virtual_address() + u64::from(index) * 16
    }

    fn write_descriptor(&mut self, index: u16, descriptor: Descriptor) {
        let address = self.descriptor_address(index);
        // SAFETY: the descriptor table is a DMA allocation of `size` entries
        // and `index < size`; the pointer is aligned to 16 bytes.
        unsafe { core::ptr::write_volatile(address as *mut Descriptor, descriptor) };
    }

    fn read_descriptor(&self, index: u16) -> Descriptor {
        let address = self.descriptor_address(index);
        // SAFETY: as in `write_descriptor`; volatile keeps the device-visible
        // ordering around the free-list updates.
        unsafe { core::ptr::read_volatile(address as *const Descriptor) }
    }

    fn pop_descriptor(&mut self) -> Option<u16> {
        if self.free_count == 0 || self.free_head == u16::MAX {
            return None;
        }
        let index = self.free_head;
        self.free_head = self.read_descriptor(index).next;
        self.free_count -= 1;
        Some(index)
    }

    fn push_descriptor(&mut self, index: u16) {
        let descriptor = Descriptor::new(0, 0, 0, self.free_head);
        self.write_descriptor(index, descriptor);
        self.free_head = index;
        self.free_count += 1;
    }

    /// Build a descriptor chain from `(physical, length, flags)` triples.
    ///
    /// Returns the head index, or `None` when fewer than `buffers.len()`
    /// descriptors are free.
    pub fn add_chain(&mut self, buffers: &[(u64, u32, u16)]) -> Option<u16> {
        if buffers.is_empty() || buffers.len() > usize::from(self.free_count) {
            return None;
        }
        let head = self.pop_descriptor()?;
        let mut current = head;
        for (index, (address, length, flags)) in buffers.iter().enumerate() {
            let next = if index + 1 < buffers.len() {
                Some(self.pop_descriptor()?)
            } else {
                None
            };
            let flags = *flags | if next.is_some() { DESC_F_NEXT } else { 0 };
            self.write_descriptor(
                current,
                Descriptor::new(*address, *length, flags, next.unwrap_or(0)),
            );
            if let Some(next) = next {
                current = next;
            }
        }
        Some(head)
    }

    /// Return a completed chain to the free list.
    pub fn free_chain(&mut self, head: u16) {
        let mut index = head;
        for _ in 0..self.size {
            if index >= self.size {
                return;
            }
            let descriptor = self.read_descriptor(index);
            self.push_descriptor(index);
            if descriptor.has_next() {
                index = descriptor.next;
            } else {
                return;
            }
        }
    }

    /// Publish a chain in the available ring and return nothing; the caller
    /// rings the notify doorbell afterwards.
    pub fn publish(&mut self, head: u16) {
        let ring = self.available.virtual_address();
        let index = self.available_index();
        let slot = u64::from(index % self.size);
        // SAFETY: the available ring has `size` 16-bit entries after the flags
        // and index words; the computed slot is in range.
        unsafe {
            core::ptr::write_volatile((ring + 4 + slot * 2) as *mut u16, head);
        }
        mmio::write_fence();
        // SAFETY: the index word is the third 16-bit field of the ring.
        unsafe {
            core::ptr::write_volatile((ring + 2) as *mut u16, index.wrapping_add(1));
        }
    }

    fn available_index(&self) -> u16 {
        // SAFETY: the available ring starts with a 16-bit flags word followed
        // by the 16-bit index.
        unsafe { core::ptr::read_volatile((self.available.virtual_address() + 2) as *const u16) }
    }

    /// Consume one used-ring element, if the device published one.
    pub fn pop_used(&mut self) -> Option<UsedElem> {
        // SAFETY: the used ring starts with flags and index words followed by
        // `size` eight-byte elements.
        let index =
            unsafe { core::ptr::read_volatile((self.used.virtual_address() + 2) as *const u16) };
        if index == self.last_used {
            return None;
        }
        let slot = u64::from(self.last_used % self.size);
        // SAFETY: the slot is `last_used % size`, so it names one of the
        // `size` eight-byte elements that follow the two ring index words.
        let element = unsafe {
            core::ptr::read_volatile(
                (self.used.virtual_address() + 4 + slot * 8) as *const UsedElem,
            )
        };
        self.last_used = self.last_used.wrapping_add(1);
        Some(element)
    }
}

/// Negotiate the driver's feature set and enable the device.
///
/// The caller must have reset the device and set ACK|DRIVER already.
pub fn negotiate_features(transport: &Transport, wanted: u64) -> Option<Features> {
    let device = transport.device_features();
    let agreed = centaur_virtio::negotiate(Features(device.0), Features(wanted))?;
    transport.set_driver_features(agreed);
    transport.status_add(STATUS_FEATURES_OK);
    if transport.status() & STATUS_FEATURES_OK == 0 {
        warn!(target: "virtio", "device rejected FEATURES_OK");
        return None;
    }
    Some(agreed)
}

/// Reset a device and enter the ACK|DRIVER state.
pub fn begin(transport: &Transport) -> bool {
    if !transport.reset() {
        warn!(target: "virtio", "device reset did not complete");
        return false;
    }
    transport.set_status(STATUS_ACKNOWLEDGE);
    transport.status_add(STATUS_DRIVER);
    true
}

/// Mark the device ready.
pub fn finish(transport: &Transport) {
    transport.status_add(STATUS_DRIVER_OK);
    info!(
        target: "virtio",
        "device status {:#x}, {} queue(s), VERSION_1 negotiated",
        transport.status(),
        transport.num_queues()
    );
}

/// The "no vector" sentinel from the virtio specification.
pub const NO_VECTOR: u16 = 0xFFFF;
