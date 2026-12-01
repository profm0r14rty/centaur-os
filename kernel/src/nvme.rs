//! NVMe controller bring-up, admin queue, one I/O queue pair, and a block driver.
//!
//! The controller is reset, its capabilities are decoded, and a 64-entry admin
//! queue pair is created in physically contiguous DMA pages. Identify
//! controller/namespace commands discover the maximum transfer size and the
//! namespace geometry. One I/O submission/completion pair is then created; its
//! MSI-X vector is delivered straight to the local APIC and wakes the thread
//! waiting in `submit`.
//!
//! Admin commands are polled (the controller's MSI-X is not enabled yet). I/O
//! commands use PRP1 for a page-aligned transfer and fall back to polling if no
//! message interrupt could be set up.

use core::sync::atomic::{AtomicBool, Ordering};

use centaur_block::{checked_range, BlockDevice, BlockError, SECTOR_SIZE};
use centaur_log::{info, warn};
use centaur_nvme::{self as nvme, Command, Completion, ControllerInfo, NamespaceInfo};
use centaur_pci::{DeviceInfo, DeviceMatch, Driver};

use crate::dma::DmaBuffer;
use crate::hoofprint::trace;
use crate::mmio::{self, CacheType, IoMapping};
use crate::pci::{self, MsiKind};
use crate::sync::{Mutex, WaitQueue};
use crate::timer;

/// Admin queue entries.
const ADMIN_QUEUE_SIZE: u16 = 64;
/// I/O queue entries.
const IO_QUEUE_SIZE: u16 = 64;
/// I/O queue identifier.
const IO_QUEUE_ID: u16 = 1;
/// Default namespace id.
const NAMESPACE_ID: u32 = 1;
/// Maximum bytes per I/O command (four pages, so PRP lists are exercised).
const MAX_TRANSFER_BYTES: usize = 16384;

/// Completion signalling shared with the interrupt handler.
static COMPLETED: AtomicBool = AtomicBool::new(false);
static WAITERS: WaitQueue = WaitQueue::new();

/// One live controller.
struct Nvme {
    registers: IoMapping,
    doorbell_stride: u32,
    admin_sq: DmaBuffer,
    admin_cq: DmaBuffer,
    admin_sq_tail: u16,
    admin_cq_head: u16,
    admin_phase: bool,
    io_sq: DmaBuffer,
    io_cq: DmaBuffer,
    io_sq_tail: u16,
    io_cq_head: u16,
    io_phase: bool,
    cid: u16,
    nsid: u32,
    block_size: u32,
    block_count: u64,
    msi: MsiKind,
    vector: u8,
}

static INSTANCE: Mutex<Option<Nvme>> = Mutex::new(None);
static READY: AtomicBool = AtomicBool::new(false);

impl Nvme {
    fn read32(&self, offset: u64) -> u32 {
        mmio::read32(self.registers.base() + offset)
    }

    fn write32(&self, offset: u64, value: u32) {
        mmio::write32(self.registers.base() + offset, value);
    }

    fn write64(&self, offset: u64, value: u64) {
        mmio::write64(self.registers.base() + offset, value);
    }

    fn status(&self) -> u32 {
        self.read32(nvme::REG_CSTS)
    }

    fn wait_ready(&self, ready: bool) -> bool {
        for _ in 0..20_000_000u32 {
            let status = self.status();
            if status & nvme::CSTS_FATAL != 0 {
                return false;
            }
            if (status & nvme::CSTS_READY != 0) == ready {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }

    fn ring_admin_sq(&mut self) {
        let doorbell =
            nvme::doorbell_offset(0, false, self.doorbell_stride).unwrap_or(nvme::REG_DOORBELLS);
        self.admin_sq_tail = self.admin_sq_tail.wrapping_add(1);
        mmio::write_fence();
        self.write32(doorbell, u32::from(self.admin_sq_tail % ADMIN_QUEUE_SIZE));
    }

    fn ring_io_sq(&mut self) {
        let doorbell = nvme::doorbell_offset(IO_QUEUE_ID, false, self.doorbell_stride)
            .unwrap_or(nvme::REG_DOORBELLS);
        self.io_sq_tail = self.io_sq_tail.wrapping_add(1);
        // Publish the command and any PRP list entries before the doorbell.
        mmio::write_fence();
        self.write32(doorbell, u32::from(self.io_sq_tail % IO_QUEUE_SIZE));
    }

    fn write_admin_command(&mut self, command: Command) {
        let offset = u64::from(self.admin_sq_tail % ADMIN_QUEUE_SIZE) * 64;
        let bytes = command.to_bytes();
        let _ = self.admin_sq.write_at(offset as usize, &bytes);
    }

    fn poll_admin(&mut self, timeout_ms: u64) -> Option<Completion> {
        let deadline = timer::ticks().saturating_add(timeout_ms);
        loop {
            let offset = u64::from(self.admin_cq_head % ADMIN_QUEUE_SIZE) * 16;
            let mut bytes = [0u8; 16];
            if !self.admin_cq.read_at(offset as usize, &mut bytes) {
                return None;
            }
            let completion = Completion::parse(&bytes)?;
            if completion.phase == self.admin_phase {
                self.admin_cq_head = self.admin_cq_head.wrapping_add(1);
                if self.admin_cq_head.is_multiple_of(ADMIN_QUEUE_SIZE) {
                    self.admin_phase = !self.admin_phase;
                }
                return Some(completion);
            }
            if timer::ticks() >= deadline {
                return None;
            }
            core::hint::spin_loop();
        }
    }

    fn admin_command(&mut self, command: Command, timeout_ms: u64) -> Option<Completion> {
        self.write_admin_command(command);
        self.ring_admin_sq();
        let doorbell = nvme::doorbell_offset(0, true, self.doorbell_stride)?;
        // The completion head doorbell is written after consuming each entry.
        let completion = self.poll_admin(timeout_ms)?;
        self.write32(doorbell, u32::from(self.admin_cq_head % ADMIN_QUEUE_SIZE));
        Some(completion)
    }

    fn identify(&mut self, cns: u32, nsid: u32) -> Option<DmaBuffer> {
        let buffer = DmaBuffer::alloc(4096)?;
        let mut command = Command::identify(self.cid, nsid, cns);
        self.cid = self.cid.wrapping_add(1);
        command.set_prps(buffer.physical(), 0);
        let completion = self.admin_command(command, 2_000)?;
        if !completion.success() {
            warn!(target: "nvme", "identify CNS {} failed: status {:#x}", cns, completion.status);
            return None;
        }
        Some(buffer)
    }

    fn create_io_queues(&mut self) -> bool {
        let mut cq = Command::create_cq(self.cid, IO_QUEUE_ID, IO_QUEUE_SIZE, 0);
        self.cid = self.cid.wrapping_add(1);
        // The create-queue commands carry the queue's physical address in PRP1.
        cq.set_prps(self.io_cq.physical(), 0);
        let Some(completion) = self.admin_command(cq, 2_000) else {
            warn!(target: "nvme", "create I/O CQ timed out");
            return false;
        };
        if !completion.success() {
            warn!(target: "nvme", "create I/O CQ failed: {:#x}", completion.status);
            return false;
        }
        let mut sq = Command::create_sq(self.cid, IO_QUEUE_ID, IO_QUEUE_SIZE, IO_QUEUE_ID);
        self.cid = self.cid.wrapping_add(1);
        sq.set_prps(self.io_sq.physical(), 0);
        let Some(completion) = self.admin_command(sq, 2_000) else {
            warn!(target: "nvme", "create I/O SQ timed out");
            return false;
        };
        if !completion.success() {
            warn!(target: "nvme", "create I/O SQ failed: {:#x}", completion.status);
            return false;
        }
        true
    }

    /// Submit one I/O command and wait for its completion.
    fn submit(&mut self, command: Command, timeout_ms: u64) -> Result<(), BlockError> {
        COMPLETED.store(false, Ordering::Release);
        let offset = u64::from(self.io_sq_tail % IO_QUEUE_SIZE) * 64;
        let bytes = command.to_bytes();
        if !self.io_sq.write_at(offset as usize, &bytes) {
            return Err(BlockError::Io);
        }
        self.ring_io_sq();

        let deadline = timer::ticks().saturating_add(timeout_ms);
        if self.msi != MsiKind::Legacy {
            loop {
                if COMPLETED.swap(false, Ordering::AcqRel) {
                    break;
                }
                let now = timer::ticks();
                if now >= deadline {
                    break;
                }
                let _ = WAITERS.wait_timeout(now.saturating_add(5).min(deadline));
            }
        }
        mmio::read_fence();

        let completion_offset = u64::from(self.io_cq_head % IO_QUEUE_SIZE) * 16;
        let mut bytes = [0u8; 16];
        if !self.io_cq.read_at(completion_offset as usize, &mut bytes) {
            return Err(BlockError::Io);
        }
        let completion = Completion::parse(&bytes).ok_or(BlockError::Io)?;
        if completion.phase != self.io_phase {
            // Poll until the device publishes the entry (covers the legacy
            // interrupt fallback and a late MSI-X).
            loop {
                if timer::ticks() >= deadline {
                    warn!(target: "nvme", "submit: completion poll timed out");
                    return Err(BlockError::Timeout);
                }
                if !self.io_cq.read_at(completion_offset as usize, &mut bytes) {
                    return Err(BlockError::Io);
                }
                let Some(candidate) = Completion::parse(&bytes) else {
                    return Err(BlockError::Io);
                };
                if candidate.phase == self.io_phase {
                    return self.finish_completion(candidate);
                }
                let _ = WAITERS.wait_timeout(timer::ticks().saturating_add(2).min(deadline));
            }
        }
        self.finish_completion(completion)
    }

    fn finish_completion(&mut self, completion: Completion) -> Result<(), BlockError> {
        self.io_cq_head = self.io_cq_head.wrapping_add(1);
        if self.io_cq_head.is_multiple_of(IO_QUEUE_SIZE) {
            self.io_phase = !self.io_phase;
        }
        if let Some(doorbell) = nvme::doorbell_offset(IO_QUEUE_ID, true, self.doorbell_stride) {
            self.write32(doorbell, u32::from(self.io_cq_head % IO_QUEUE_SIZE));
        }
        if completion.status == 0 {
            Ok(())
        } else {
            warn!(target: "nvme", "I/O command status {:#x}", completion.status);
            Err(BlockError::Io)
        }
    }

    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let blocks = checked_range(lba, buf.len(), self.block_size as usize, self.block_count)?;
        if blocks == 0 {
            return Ok(());
        }
        let mut sector = lba;
        let mut offset = 0;
        while offset < buf.len() {
            let per_request = (MAX_TRANSFER_BYTES / self.block_size as usize).max(1);
            let count = (blocks - offset / self.block_size as usize).min(per_request);
            let bytes = count * self.block_size as usize;
            let buffer = DmaBuffer::alloc(bytes).ok_or(BlockError::Io)?;
            let mut command = Command::read(self.cid, self.nsid, sector, (count - 1) as u16);
            self.cid = self.cid.wrapping_add(1);
            let plan = nvme::plan_prps(buffer.physical(), bytes, 4096).ok_or(BlockError::Io)?;
            let prp_list = build_prp_list(&plan, buffer.physical(), bytes)?;
            let prp2 = prp_list
                .as_ref()
                .map(|list| list.physical())
                .unwrap_or(plan.prp2);
            command.set_prps(plan.prp1, prp2);
            self.submit(command, 2_000)?;
            if !buffer.read_at(0, &mut buf[offset..offset + bytes]) {
                return Err(BlockError::Io);
            }
            offset += bytes;
            sector += count as u64;
        }
        Ok(())
    }

    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        let blocks = checked_range(lba, buf.len(), self.block_size as usize, self.block_count)?;
        if blocks == 0 {
            return Ok(());
        }
        let mut sector = lba;
        let mut offset = 0;
        while offset < buf.len() {
            let per_request = (MAX_TRANSFER_BYTES / self.block_size as usize).max(1);
            let count = (blocks - offset / self.block_size as usize).min(per_request);
            let bytes = count * self.block_size as usize;
            let mut buffer = DmaBuffer::alloc(bytes).ok_or(BlockError::Io)?;
            if !buffer.write_at(0, &buf[offset..offset + bytes]) {
                return Err(BlockError::Io);
            }
            let mut command = Command::write(self.cid, self.nsid, sector, (count - 1) as u16);
            self.cid = self.cid.wrapping_add(1);
            let plan = nvme::plan_prps(buffer.physical(), bytes, 4096).ok_or(BlockError::Io)?;
            let prp_list = build_prp_list(&plan, buffer.physical(), bytes)?;
            let prp2 = prp_list
                .as_ref()
                .map(|list| list.physical())
                .unwrap_or(plan.prp2);
            command.set_prps(plan.prp1, prp2);
            self.submit(command, 2_000)?;
            offset += bytes;
            sector += count as u64;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        let command = Command::flush(self.cid, self.nsid);
        self.cid = self.cid.wrapping_add(1);
        self.submit(command, 2_000)
    }
}

/// Build a PRP list page when the buffer crosses a page boundary.
///
/// The returned buffer must stay alive until the command completes; the caller
/// keeps it in a local for exactly that reason.
fn build_prp_list(
    plan: &centaur_nvme::PrpPlan,
    address: u64,
    length: usize,
) -> Result<Option<DmaBuffer>, BlockError> {
    if !plan.needs_list() {
        return Ok(None);
    }
    let mut entries = alloc::vec![0u64; plan.list_entries];
    let count =
        centaur_nvme::fill_prp_list(&mut entries, address, length, 4096).ok_or(BlockError::Io)?;
    let mut list = DmaBuffer::alloc(count * 8).ok_or(BlockError::Io)?;
    let mut bytes = alloc::vec![0u8; count * 8];
    for (index, entry) in entries.iter().take(count).enumerate() {
        bytes[index * 8..index * 8 + 8].copy_from_slice(&entry.to_le_bytes());
    }
    if !list.write_at(0, &bytes) {
        return Err(BlockError::Io);
    }
    Ok(Some(list))
}

/// The MSI-X handler: wake the waiting I/O thread.
fn on_interrupt() {
    mmio::read_fence();
    COMPLETED.store(true, Ordering::Release);
    WAITERS.wake_all();
}

/// The driver object registered with the PCI bus.
pub struct NvmeDriver;

static DRIVER: NvmeDriver = NvmeDriver;

impl Driver for NvmeDriver {
    fn name(&self) -> &'static str {
        "nvme"
    }

    fn device_match(&self) -> DeviceMatch {
        DeviceMatch {
            vendor: None,
            device: None,
            class: Some(0x01),
            subclass: Some(0x08),
            prog_if: None,
        }
    }

    fn attach(&self, device: &DeviceInfo) -> bool {
        init_device(device.index)
    }
}

/// The driver object for the PCI registry.
pub fn driver() -> &'static dyn Driver {
    &DRIVER
}

/// Initialise the NVMe controller at PCI scan index `index`.
pub fn init_device(index: usize) -> bool {
    let Some(device) = pci::device(index) else {
        return false;
    };
    let Some(bar) = device
        .bars
        .first()
        .copied()
        .flatten()
        .filter(|bar| bar.is_memory())
    else {
        warn!(target: "nvme", "controller has no memory BAR0");
        return false;
    };
    let Some(registers) = mmio::ioremap(bar.base, bar.size.min(1 << 20), CacheType::Uncached)
    else {
        warn!(target: "nvme", "cannot map the controller registers");
        return false;
    };

    let capabilities = mmio::read64(registers.base() + nvme::REG_CAP);
    let doorbell_stride = ((capabilities >> 32) & 0xF) as u32;
    let max_entries = (capabilities & 0xFFFF) as u16;
    let minimum_page = ((capabilities >> 48) & 0xF) as u8;
    if minimum_page > 0 {
        warn!(target: "nvme", "controller requires a page size above 4 KiB");
        return false;
    }
    let version = mmio::read32(registers.base() + nvme::REG_VERSION);
    info!(
        target: "nvme",
        "CAP {:#x} max entries {} doorbell stride {} version {}.{}.{}",
        capabilities,
        max_entries,
        doorbell_stride,
        (version >> 16) & 0xFFFF,
        (version >> 8) & 0xFF,
        version & 0xFF,
    );

    let Some(admin_sq) = DmaBuffer::alloc(u64::from(ADMIN_QUEUE_SIZE) as usize * 64) else {
        warn!(target: "nvme", "cannot allocate the admin submission queue");
        return false;
    };
    let Some(admin_cq) = DmaBuffer::alloc(4096) else {
        warn!(target: "nvme", "cannot allocate the admin completion queue");
        return false;
    };
    let Some(io_sq) = DmaBuffer::alloc(4096) else {
        warn!(target: "nvme", "cannot allocate the I/O submission queue");
        return false;
    };
    let Some(io_cq) = DmaBuffer::alloc(4096) else {
        warn!(target: "nvme", "cannot allocate the I/O completion queue");
        return false;
    };
    let mut controller = Nvme {
        registers,
        doorbell_stride,
        admin_sq,
        admin_cq,
        admin_sq_tail: 0,
        admin_cq_head: 0,
        admin_phase: true,
        io_sq,
        io_cq,
        io_sq_tail: 0,
        io_cq_head: 0,
        io_phase: true,
        cid: 1,
        nsid: NAMESPACE_ID,
        block_size: SECTOR_SIZE as u32,
        block_count: 0,
        msi: MsiKind::Legacy,
        vector: 0,
    };
    if max_entries + 1 < ADMIN_QUEUE_SIZE || max_entries + 1 < IO_QUEUE_SIZE {
        warn!(target: "nvme", "controller queues are too small");
        return false;
    }

    // Reset and configure the controller.
    controller.write32(nvme::REG_CC, 0);
    if !controller.wait_ready(false) {
        warn!(target: "nvme", "controller did not leave the ready state");
        return false;
    }
    controller.write32(
        nvme::REG_AQA,
        (u32::from(ADMIN_QUEUE_SIZE - 1) << 16) | u32::from(ADMIN_QUEUE_SIZE - 1),
    );
    controller.write64(nvme::REG_ASQ, controller.admin_sq.physical());
    controller.write64(nvme::REG_ACQ, controller.admin_cq.physical());
    controller.write32(nvme::REG_CC, nvme::controller_configuration(6, 4));
    if !controller.wait_ready(true) {
        warn!(target: "nvme", "controller did not become ready");
        return false;
    }

    let Some(identification) = controller.identify(nvme::CNS_CONTROLLER, 0) else {
        return false;
    };
    let controller_info: ControllerInfo =
        nvme::parse_identify_controller(identification.as_slice()).unwrap_or(ControllerInfo {
            mdts: 0,
            cntlid: 0,
            version: 0,
        });
    info!(
        target: "nvme",
        "identify controller: MDTS {}, CNTLID {:#x}, version {}.{}.{}",
        controller_info.mdts,
        controller_info.cntlid,
        (controller_info.version >> 16) & 0xFFFF,
        (controller_info.version >> 8) & 0xFF,
        controller_info.version & 0xFF,
    );

    let Some(namespace) = controller.identify(nvme::CNS_NAMESPACE, NAMESPACE_ID) else {
        warn!(target: "nvme", "namespace {NAMESPACE_ID} is not present");
        return false;
    };
    let Some(namespace_info): Option<NamespaceInfo> =
        nvme::parse_identify_namespace(namespace.as_slice())
    else {
        warn!(target: "nvme", "cannot parse the namespace identify page");
        return false;
    };
    if !namespace_info.block_size.is_power_of_two()
        || namespace_info.block_size < SECTOR_SIZE as u32
        || namespace_info.block_size as usize > MAX_TRANSFER_BYTES
    {
        warn!(
            target: "nvme",
            "unsupported logical block size {}",
            namespace_info.block_size
        );
        return false;
    }
    controller.block_size = namespace_info.block_size;
    controller.block_count = namespace_info.nsze;

    // Enable MSI-X before creating the I/O queue so its IV is valid.
    if let Some(vector) = pci::allocate_vector() {
        if pci::register_handler(vector, on_interrupt) {
            if let Some(kind) = pci::enable_msi(&device, vector) {
                controller.msi = kind;
                controller.vector = vector;
            }
        }
    }

    if !controller.create_io_queues() {
        return false;
    }

    let sectors = controller.block_count;
    let block_size = controller.block_size;
    let msi = controller.msi;
    *INSTANCE.lock() = Some(controller);
    READY.store(true, Ordering::Release);
    info!(
        target: "nvme",
        "ready: namespace {} {} blocks of {} bytes ({} MiB), queue {}, {}",
        NAMESPACE_ID,
        sectors,
        block_size,
        (u128::from(sectors) * u128::from(block_size) / (1024 * 1024)) as u64,
        IO_QUEUE_SIZE,
        msi.as_str(),
    );
    crate::kprintln!(
        "QTEST: nvme ready blocks={} block_size={} irq={}",
        sectors,
        block_size,
        msi.as_str()
    );
    true
}

/// The `BlockDevice` implementation.
pub struct NvmeBlockDevice;

static BLOCK: NvmeBlockDevice = NvmeBlockDevice;

impl BlockDevice for NvmeBlockDevice {
    fn block_size(&self) -> usize {
        INSTANCE
            .lock()
            .as_ref()
            .map(|device| device.block_size as usize)
            .unwrap_or(SECTOR_SIZE)
    }

    fn block_count(&self) -> u64 {
        INSTANCE
            .lock()
            .as_ref()
            .map(|device| device.block_count)
            .unwrap_or(0)
    }

    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        trace!(
            centaur_trace::events::DISK_READ,
            lba as u32,
            (buf.len() / SECTOR_SIZE) as u32,
            1
        );
        let mut guard = INSTANCE.lock();
        let device = guard.as_mut().ok_or(BlockError::NotReady)?;
        device.read_blocks(lba, buf)
    }

    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        trace!(
            centaur_trace::events::DISK_WRITE,
            lba as u32,
            (buf.len() / SECTOR_SIZE) as u32,
            1
        );
        let mut guard = INSTANCE.lock();
        let device = guard.as_mut().ok_or(BlockError::NotReady)?;
        device.write_blocks(lba, buf)
    }

    fn flush(&self) -> Result<(), BlockError> {
        let mut guard = INSTANCE.lock();
        let device = guard.as_mut().ok_or(BlockError::NotReady)?;
        device.flush()
    }
}

/// The block device, if an NVMe controller initialised.
pub fn block_device() -> Option<&'static dyn BlockDevice> {
    if READY.load(Ordering::Acquire) {
        Some(&BLOCK)
    } else {
        None
    }
}

#[cfg(feature = "qtest-nvme")]
/// Write and read back a few sectors to prove interrupt completion works.
pub fn self_test() -> bool {
    let Some(device) = block_device() else {
        return false;
    };
    let block_size = device.block_size();
    if block_size < SECTOR_SIZE || device.block_count() < 8 {
        return false;
    }
    // A two-page transfer uses PRP2 directly; four pages force a PRP list.
    for (size, label) in [(8192usize, "two-page"), (16384usize, "PRP-list")] {
        if device.block_count() < (size / SECTOR_SIZE) as u64 {
            continue;
        }
        let mut large = alloc::vec![0u8; size];
        let mut large_read = alloc::vec![0u8; size];
        for (index, byte) in large.iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(13).wrapping_add(5);
        }
        if let Err(error) = device.write_blocks(0, &large) {
            warn!(target: "nvme", "{label} write failed: {error}");
            return false;
        }
        if let Err(error) = device.read_blocks(0, &mut large_read) {
            warn!(target: "nvme", "{label} read failed: {error}");
            return false;
        }
        if large_read != large {
            let offset = large
                .iter()
                .zip(large_read.iter())
                .position(|(written, read)| written != read)
                .unwrap_or(0);
            warn!(
                target: "nvme",
                "{label} mismatch at offset {}: wrote {:02x} read {:02x}",
                offset,
                large[offset],
                large_read[offset]
            );
            return false;
        }
    }
    let mut buffer = alloc::vec![0u8; block_size];
    let mut readback = alloc::vec![0u8; block_size];
    let mut state = 0xA5A5_1234_5678_9ABCu64;
    for iteration in 0..64u64 {
        state = state
            .wrapping_mul(2862933555777941757)
            .wrapping_add(3037000493);
        let lba = state % device.block_count();
        for (index, byte) in buffer.iter_mut().enumerate() {
            *byte = (state >> 24) as u8 ^ index as u8 ^ iteration as u8;
        }
        if let Err(error) = device.write_blocks(lba, &buffer) {
            warn!(target: "nvme", "self-test write failed at iteration {iteration} lba {lba}: {error}");
            return false;
        }
        if let Err(error) = device.read_blocks(lba, &mut readback) {
            warn!(target: "nvme", "self-test read failed at iteration {iteration} lba {lba}: {error}");
            return false;
        }
        if readback != buffer {
            warn!(
                target: "nvme",
                "self-test mismatch at iteration {iteration} lba {lba}: wrote {:02x?} read {:02x?}",
                &buffer[..8],
                &readback[..8]
            );
            return false;
        }
    }
    if device.flush().is_err() {
        warn!(target: "nvme", "self-test flush failed");
        return false;
    }
    crate::kprintln!("QTEST: nvme ok sectors=64");
    true
}
