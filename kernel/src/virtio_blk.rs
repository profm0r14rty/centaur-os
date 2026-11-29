//! virtio-blk: a modern virtio-pci block driver with interrupt completion.
//!
//! One split virtqueue (queue 0) carries read, write, and flush requests. Each
//! request is a three-descriptor chain: the 16-byte request header (device
//! readable), the data buffer (readable for writes, writable for reads), and a
//! one-byte status (device writable). The device raises the MSI-X vector
//! programmed into the queue; the handler acknowledges the ISR, sets a flag,
//! and wakes the waiting thread.
//!
//! Buffers are physically contiguous [`DmaBuffer`]s. The driver presents the
//! [`BlockDevice`] trait from `centaur-block` so Phase 7 can use virtio-blk and
//! NVMe interchangeably.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_block::{checked_range, BlockDevice, BlockError, SECTOR_SIZE};
use centaur_log::{info, warn};
use centaur_pci::{DeviceInfo, DeviceMatch, Driver};
use centaur_virtio::{
    BlkRequestHeader, BlkStatus, RequestType, DESC_F_WRITE, VIRTIO_BLK_F_FLUSH, VIRTIO_F_VERSION_1,
};

use crate::dma::DmaBuffer;
use crate::hoofprint::trace;
use crate::mmio;
use crate::pci::{self, MsiKind};
use crate::sync::{Mutex, WaitQueue};
use crate::timer;
use crate::virtio::{self, Transport, VirtQueue};

/// Request header size in bytes.
const REQUEST_HEADER_SIZE: usize = 16;
/// Status byte offset inside the request page.
const REQUEST_STATUS_OFFSET: usize = 16;
/// Largest transfer issued in one request (one 4 KiB page of sectors).
const MAX_SECTORS_PER_REQUEST: usize = 8;
/// Completion timeout in milliseconds.
const COMPLETION_TIMEOUT_MS: u64 = 2_000;
/// virtio-blk device id (modern).
const VIRTIO_BLK_DEVICE_ID: u16 = 0x1042;
/// virtio-blk transitional device id.
const VIRTIO_BLK_TRANSITIONAL_ID: u16 = 0x1001;
/// virtio vendor id.
const VIRTIO_VENDOR_ID: u16 = 0x1AF4;

/// Interrupt signalling shared with the handler (which cannot take the state
/// lock without risking a same-CPU deadlock).
struct Signalling {
    isr: AtomicU64,
    completed: AtomicBool,
    waiters: WaitQueue,
}

static SIGNAL: Signalling = Signalling {
    isr: AtomicU64::new(0),
    completed: AtomicBool::new(false),
    waiters: WaitQueue::new(),
};

/// The live device, if one was initialised.
static INSTANCE: Mutex<Option<VirtioBlk>> = Mutex::new(None);
/// Whether the block trait is usable.
static READY: AtomicBool = AtomicBool::new(false);

/// One initialised virtio-blk device.
struct VirtioBlk {
    transport: Transport,
    queue: VirtQueue,
    capacity_sectors: u64,
    request: DmaBuffer,
    notify_offset: u16,
}

impl VirtioBlk {
    fn submit(
        &mut self,
        request: RequestType,
        sector: u64,
        mut data: Option<&mut [u8]>,
    ) -> Result<(), BlockError> {
        let header = BlkRequestHeader::new(request, sector).to_bytes();
        if !self.request.write_at(0, &header) {
            return Err(BlockError::Io);
        }
        if !self.request.write_u8(REQUEST_STATUS_OFFSET, 0xFF) {
            return Err(BlockError::Io);
        }

        let buffer = match data.as_ref() {
            Some(bytes) => {
                let mut allocation = DmaBuffer::alloc(bytes.len()).ok_or(BlockError::Io)?;
                if matches!(request, RequestType::Write) && !allocation.write_at(0, bytes) {
                    return Err(BlockError::Io);
                }
                Some(allocation)
            }
            None => None,
        };
        let data_flags = match request {
            RequestType::Read => DESC_F_WRITE,
            _ => 0,
        };

        let data_length = data.as_ref().map(|bytes| bytes.len()).unwrap_or(0);
        let mut buffers: Vec<(u64, u32, u16)> = Vec::with_capacity(3);
        buffers.push((self.request.physical(), REQUEST_HEADER_SIZE as u32, 0));
        if let Some(buffer) = &buffer {
            buffers.push((buffer.physical(), data_length as u32, data_flags));
        }
        buffers.push((
            self.request.physical() + REQUEST_STATUS_OFFSET as u64,
            1,
            DESC_F_WRITE,
        ));
        let Some(head) = self.queue.add_chain(&buffers) else {
            return Err(BlockError::Io);
        };
        SIGNAL.completed.store(false, Ordering::Release);
        self.queue.publish(head);
        self.transport.notify(0, self.notify_offset);
        // The request header and status byte were written before the doorbell;
        // `notify` contains the release fence.

        let completed = wait_for_completion();
        mmio::read_fence();
        if !completed {
            warn!(target: "virtio-blk", "request timed out");
            return Err(BlockError::Timeout);
        }
        let used = self.queue.pop_used().ok_or(BlockError::Timeout)?;
        if used.id != u32::from(head) {
            return Err(BlockError::Io);
        }
        self.queue.free_chain(head);

        let status = self
            .request
            .read_u8(REQUEST_STATUS_OFFSET)
            .ok_or(BlockError::Io)?;
        match BlkStatus::from_byte(status) {
            BlkStatus::Ok => {}
            _ => return Err(BlockError::Io),
        }

        if let (RequestType::Read, Some(buffer), Some(destination)) =
            (request, &buffer, data.as_mut())
        {
            if !buffer.read_at(0, destination) {
                return Err(BlockError::Io);
            }
        }
        Ok(())
    }
}

/// Block until the interrupt flags completion or the deadline passes.
///
/// The queue wakes the waiter immediately; the short timeout re-checks the
/// predicate so a wakeup that races with the block cannot be lost.
fn wait_for_completion() -> bool {
    let deadline = timer::ticks().saturating_add(COMPLETION_TIMEOUT_MS);
    loop {
        if SIGNAL.completed.swap(false, Ordering::AcqRel) {
            return true;
        }
        let now = timer::ticks();
        if now >= deadline {
            return false;
        }
        let slice = now.saturating_add(10).min(deadline);
        let _ = SIGNAL.waiters.wait_timeout(slice);
    }
}

/// The MSI-X handler: acknowledge the ISR and wake the waiter.
fn on_interrupt() {
    let isr = SIGNAL.isr.load(Ordering::Acquire);
    if isr != 0 {
        let _ = mmio::read8(isr);
    }
    mmio::read_fence();
    SIGNAL.completed.store(true, Ordering::Release);
    SIGNAL.waiters.wake_all();
}

/// The driver object registered with the PCI bus.
pub struct VirtioBlkDriver;

static DRIVER: VirtioBlkDriver = VirtioBlkDriver;

impl Driver for VirtioBlkDriver {
    fn name(&self) -> &'static str {
        "virtio-blk"
    }

    fn device_match(&self) -> DeviceMatch {
        DeviceMatch {
            vendor: Some(VIRTIO_VENDOR_ID),
            device: None,
            class: None,
            subclass: None,
            prog_if: None,
        }
    }

    fn attach(&self, device: &DeviceInfo) -> bool {
        if device.device_id != VIRTIO_BLK_DEVICE_ID
            && device.device_id != VIRTIO_BLK_TRANSITIONAL_ID
        {
            return false;
        }
        init_device(device.index)
    }
}

/// The driver object for the PCI registry.
pub fn driver() -> &'static dyn Driver {
    &DRIVER
}

/// Initialise the virtio-blk function at PCI scan index `index`.
pub fn init_device(index: usize) -> bool {
    let Some(pci_device) = pci::device(index) else {
        return false;
    };
    let Some(transport) = Transport::discover(&pci_device) else {
        warn!(target: "virtio-blk", "cannot map the virtio-pci transport");
        return false;
    };
    if !virtio::begin(&transport) {
        return false;
    }
    let wanted = VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH;
    let Some(_features) = virtio::negotiate_features(&transport, wanted) else {
        warn!(target: "virtio-blk", "feature negotiation failed (requires VERSION_1)");
        return false;
    };

    transport.select_queue(0);
    let device_size = transport.queue_size();
    if device_size == 0 {
        warn!(target: "virtio-blk", "device has no virtqueue 0");
        return false;
    }
    let size = device_size.min(MAX_SECTORS_PER_REQUEST as u16 * 2).max(2);
    let size = size.next_power_of_two().min(device_size);
    let Some(queue) = VirtQueue::new(size) else {
        warn!(target: "virtio-blk", "cannot allocate a queue of {size} entries");
        return false;
    };

    let vector = pci::allocate_vector().unwrap_or(0);
    let msi = if vector != 0 && pci::register_handler(vector, on_interrupt) {
        pci::enable_msi(&pci_device, vector).unwrap_or(MsiKind::Legacy)
    } else {
        MsiKind::Legacy
    };
    SIGNAL.isr.store(transport.isr.base, Ordering::Release);

    transport.set_queue_size(size);
    transport.set_queue_addresses(
        queue.descriptor_physical(),
        queue.available_physical(),
        queue.used_physical(),
    );
    if msi != MsiKind::Legacy {
        transport.set_queue_msix_vector(0);
    }
    transport.set_config_msix_vector(virtio::NO_VECTOR);
    transport.enable_queue();
    let notify_offset = transport.queue_notify_offset();
    virtio::finish(&transport);

    let capacity_sectors = transport.config_u64(0).unwrap_or(0);
    let Some(mut request) = DmaBuffer::alloc(REQUEST_HEADER_SIZE + 1) else {
        warn!(target: "virtio-blk", "cannot allocate the request page");
        return false;
    };
    if !request.write_u8(REQUEST_STATUS_OFFSET, 0xFF) {
        return false;
    }
    let device = VirtioBlk {
        transport,
        queue,
        capacity_sectors,
        request,
        notify_offset,
    };
    *INSTANCE.lock() = Some(device);
    READY.store(true, Ordering::Release);
    info!(
        target: "virtio-blk",
        "ready: {} sectors ({} MiB), queue {} entries, {}",
        capacity_sectors,
        capacity_sectors / 2048,
        size,
        msi.as_str()
    );
    crate::kprintln!(
        "QTEST: virtio-blk ready sectors={} queue={} irq={}",
        capacity_sectors,
        size,
        msi.as_str()
    );
    true
}

/// The `BlockDevice` implementation exposed to Phase 7.
pub struct VirtioBlockDevice;

static BLOCK: VirtioBlockDevice = VirtioBlockDevice;

impl BlockDevice for VirtioBlockDevice {
    fn block_size(&self) -> usize {
        SECTOR_SIZE
    }

    fn block_count(&self) -> u64 {
        INSTANCE
            .lock()
            .as_ref()
            .map(|device| device.capacity_sectors)
            .unwrap_or(0)
    }

    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        trace!(
            centaur_trace::events::DISK_READ,
            lba as u32,
            (buf.len() / SECTOR_SIZE) as u32,
            0
        );
        let mut guard = INSTANCE.lock();
        let device = guard.as_mut().ok_or(BlockError::NotReady)?;
        let blocks = checked_range(lba, buf.len(), SECTOR_SIZE, device.capacity_sectors)?;
        if blocks == 0 {
            return Ok(());
        }
        let mut sector = lba;
        let mut offset = 0;
        while offset < buf.len() {
            let count = (blocks - offset / SECTOR_SIZE).min(MAX_SECTORS_PER_REQUEST);
            let end = offset + count * SECTOR_SIZE;
            device.submit(RequestType::Read, sector, Some(&mut buf[offset..end]))?;
            offset = end;
            sector += count as u64;
        }
        Ok(())
    }

    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        trace!(
            centaur_trace::events::DISK_WRITE,
            lba as u32,
            (buf.len() / SECTOR_SIZE) as u32,
            0
        );
        let mut guard = INSTANCE.lock();
        let device = guard.as_mut().ok_or(BlockError::NotReady)?;
        let blocks = checked_range(lba, buf.len(), SECTOR_SIZE, device.capacity_sectors)?;
        if blocks == 0 {
            return Ok(());
        }
        let mut sector = lba;
        let mut offset = 0;
        while offset < buf.len() {
            let count = (blocks - offset / SECTOR_SIZE).min(MAX_SECTORS_PER_REQUEST);
            let end = offset + count * SECTOR_SIZE;
            // A read-only borrow is enough: the driver copies it into its DMA
            // buffer. `submit` needs `&mut` for the read direction only.
            let mut chunk = buf[offset..end].to_vec();
            device.submit(RequestType::Write, sector, Some(chunk.as_mut_slice()))?;
            offset = end;
            sector += count as u64;
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), BlockError> {
        let mut guard = INSTANCE.lock();
        let device = guard.as_mut().ok_or(BlockError::NotReady)?;
        device.submit(RequestType::Flush, 0, None)
    }
}

/// The block device, if virtio-blk initialised.
pub fn block_device() -> Option<&'static dyn BlockDevice> {
    if READY.load(Ordering::Acquire) {
        Some(&BLOCK)
    } else {
        None
    }
}

#[cfg(feature = "qtest-virtio-blk")]
/// Exercise the device: a known pattern, a flush, then 1000 random sectors.
///
/// Every write is read back and compared byte for byte. The random sectors are
/// drawn from a deterministic LCG so a failure can be reproduced from the
/// printed iteration number.
pub fn self_test() -> bool {
    let Some(device) = block_device() else {
        return false;
    };
    let count = device.block_count();
    if count < 2 {
        warn!(target: "virtio-blk", "device too small for the self-test");
        return false;
    }
    let mut sector = [0u8; SECTOR_SIZE];
    for (index, byte) in sector.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(31).wrapping_add(7);
    }
    if device.write_blocks(0, &sector).is_err() || device.flush().is_err() {
        warn!(target: "virtio-blk", "pattern write/flush failed");
        return false;
    }
    let mut readback = [0u8; SECTOR_SIZE];
    if device.read_blocks(0, &mut readback).is_err() || readback != sector {
        warn!(target: "virtio-blk", "pattern read-back mismatch");
        return false;
    }

    let mut state = 0x1234_5678_9ABC_DEF0u64;
    let usable = count.min(1 << 20);
    for iteration in 0..1000u64 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let lba = state % usable;
        let tag = (state >> 32) as u8 ^ iteration as u8;
        for (index, byte) in sector.iter_mut().enumerate() {
            *byte = tag.wrapping_add(index as u8).wrapping_mul(17);
        }
        if device.write_blocks(lba, &sector).is_err() {
            warn!(target: "virtio-blk", "random write failed at iteration {iteration} lba {lba}");
            return false;
        }
        readback.fill(0);
        if device.read_blocks(lba, &mut readback).is_err() || readback != sector {
            warn!(target: "virtio-blk", "random verify failed at iteration {iteration} lba {lba}");
            return false;
        }
    }
    if device.flush().is_err() {
        warn!(target: "virtio-blk", "final flush failed");
        return false;
    }
    crate::kprintln!("QTEST: virtio-blk ok sectors=1000");
    info!(
        target: "virtio-blk",
        "self-test passed: 1000 random sectors written, flushed, read back"
    );
    true
}
