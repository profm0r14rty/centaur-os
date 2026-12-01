//! AHCI/SATA block driver.
//!
//! One HBA is reset and its implemented ports are enumerated. The first port
//! with an ATA (not ATAPI) signature gets a command list, FIS receive area,
//! command table, and a 32 KiB bounce buffer, all physically contiguous. The
//! driver issues `IDENTIFY DEVICE` and then implements the [`BlockDevice`]
//! trait with `READ DMA EXT`/`WRITE DMA EXT`/`FLUSH CACHE EXT`.
//!
//! Completion is polled through `PxCI` with a deadline; when the HBA's MSI
//! capability is usable the interrupt handler clears `PxIS` and wakes the
//! waiter, so the poll observes completion immediately. Polling is kept as the
//! fallback so a platform without MSI still works.
//!
//! NCQ is not used: commands go through slot 0 one at a time. The structures
//! and field decoding live in `centaur-ahci` and are host-tested.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_ahci::{self as ahci, build_prdt, CommandHeader, H2dFis, Identify, Signature};
use centaur_block::{checked_range, BlockDevice, BlockError, SECTOR_SIZE};
use centaur_log::{info, warn};
use centaur_pci::{DeviceInfo, DeviceMatch, Driver};

use crate::dma::DmaBuffer;
use crate::hoofprint::trace;
use crate::mmio::{self, CacheType, IoMapping};
use crate::pci::{self, MsiKind};
use crate::sync::{Mutex, WaitQueue};
use crate::timer;

/// Command slot used by every request.
const COMMAND_SLOT: u32 = 1;
/// Largest transfer in one command, in bytes (eight 4 KiB PRDT entries).
const MAX_TRANSFER_BYTES: usize = 32 * 1024;
/// Sectors in one transfer.
const MAX_TRANSFER_SECTORS: usize = MAX_TRANSFER_BYTES / SECTOR_SIZE;
/// Completion timeout in milliseconds.
const COMPLETION_TIMEOUT_MS: u64 = 2_000;
/// Interrupt bits enabled on the active port.
#[cfg(not(feature = "qtest-ahci-poll"))]
const PORT_INTERRUPTS: u32 = ahci::PORT_IS_DHRS
    | ahci::PORT_IS_PSS
    | ahci::PORT_IS_SDBS
    | ahci::PORT_IS_TFES
    | ahci::PORT_IS_INFRS;

/// Completion signalling shared with the MSI handler.
struct Signalling {
    completed: AtomicBool,
    waiters: WaitQueue,
}

static SIGNAL: Signalling = Signalling {
    completed: AtomicBool::new(false),
    waiters: WaitQueue::new(),
};
/// MMIO address of the active port register block, for the handler.
#[cfg(not(feature = "qtest-ahci-poll"))]
static ACTIVE_PORT: AtomicU64 = AtomicU64::new(0);
/// The live device, if one was initialised.
static INSTANCE: Mutex<Option<Ahci>> = Mutex::new(None);
/// Whether the block trait is usable.
static READY: AtomicBool = AtomicBool::new(false);

/// One initialised AHCI port.
struct Ahci {
    registers: IoMapping,
    port: u8,
    port_base: u64,
    command_list: DmaBuffer,
    fis: DmaBuffer,
    table: DmaBuffer,
    data: DmaBuffer,
    block_count: u64,
    msi: MsiKind,
    vector: u8,
}

impl Ahci {
    fn read32(&self, offset: u64) -> u32 {
        mmio::read32(self.registers.base() + offset)
    }

    fn write32(&self, offset: u64, value: u32) {
        mmio::write32(self.registers.base() + offset, value);
    }

    fn port_read(&self, offset: u64) -> u32 {
        mmio::read32(self.port_base + offset)
    }

    fn port_write(&self, offset: u64, value: u32) {
        mmio::write32(self.port_base + offset, value);
    }

    fn port_set(&self, offset: u64, bits: u32) {
        self.port_write(offset, self.port_read(offset) | bits);
    }

    fn port_clear(&self, offset: u64, bits: u32) {
        self.port_write(offset, self.port_read(offset) & !bits);
    }

    /// Wait for `mask` to become clear in a port register.
    fn wait_clear(&self, offset: u64, mask: u32) -> bool {
        for _ in 0..20_000_000u32 {
            if self.port_read(offset) & mask == 0 {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }

    /// Wait for `mask` to become set in a port register.
    fn wait_set(&self, offset: u64, mask: u32) -> bool {
        for _ in 0..20_000_000u32 {
            if self.port_read(offset) & mask == mask {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }

    /// Wait for the device's first D2H FIS after the FIS engine starts.
    ///
    /// `PxSIG` reads as all ones until that FIS arrives; QEMU and real HBAs
    /// both update it at that point. The 20M spin covers a slow link without
    /// depending on timer interrupts during probe.
    fn wait_signature(&self) -> bool {
        for _ in 0..20_000_000u32 {
            let interrupt = self.port_read(ahci::PORT_IS);
            let signature = self.port_read(ahci::PORT_SIG);
            if interrupt & ahci::PORT_IS_DHRS != 0 || signature != u32::MAX {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }

    fn stop_port(&self) -> bool {
        self.port_clear(ahci::PORT_CMD, ahci::PORT_CMD_ST);
        if !self.wait_clear(ahci::PORT_CMD, ahci::PORT_CMD_CR) {
            return false;
        }
        self.port_clear(ahci::PORT_CMD, ahci::PORT_CMD_FRE);
        self.wait_clear(ahci::PORT_CMD, ahci::PORT_CMD_FR)
    }

    fn start_port(&self) -> bool {
        self.port_set(ahci::PORT_CMD, ahci::PORT_CMD_FRE);
        if !self.wait_set(ahci::PORT_CMD, ahci::PORT_CMD_FR) {
            return false;
        }
        self.port_set(ahci::PORT_CMD, ahci::PORT_CMD_ST);
        self.wait_set(ahci::PORT_CMD, ahci::PORT_CMD_CR)
    }

    /// Wait for the command slot to retire.
    fn wait_completion(&self) -> bool {
        let deadline = timer::ticks().saturating_add(COMPLETION_TIMEOUT_MS);
        loop {
            if self.port_read(ahci::PORT_CI) & COMMAND_SLOT == 0 {
                mmio::read_fence();
                return true;
            }
            let now = timer::ticks();
            if now >= deadline {
                return false;
            }
            let until = now.saturating_add(10).min(deadline);
            let _ = SIGNAL.waiters.wait_timeout(until);
        }
    }

    /// Issue one command, optionally with a DMA data phase.
    ///
    /// `write` selects the host-to-device direction. `bytes` is the transfer
    /// length in bytes; reads land in `self.data` and writes are read from it.
    fn execute(&mut self, fis: H2dFis, bytes: usize, write: bool) -> Result<(), BlockError> {
        if bytes > self.data.len() as usize {
            return Err(BlockError::InvalidArgument);
        }
        self.port_write(ahci::PORT_IS, u32::MAX);

        // Slot 0 and its command table are the only structures in use.
        let header_size = ahci::COMMAND_HEADER_SIZE;
        let table_size =
            ahci::COMMAND_TABLE_PRDT_OFFSET + ahci::MAX_PRDT_ENTRIES * ahci::PRDT_ENTRY_SIZE;
        let header = &mut self.command_list.as_mut_slice()[..header_size];
        header.fill(0);
        let table = &mut self.table.as_mut_slice()[..table_size];
        table.fill(0);
        table[..20].copy_from_slice(&fis.to_bytes());

        let mut entries = 0u16;
        if bytes != 0 {
            let physical = self.data.physical();
            let mut segments: [(u64, u32); ahci::MAX_PRDT_ENTRIES] =
                [(0, 0); ahci::MAX_PRDT_ENTRIES];
            let mut offset = 0usize;
            let mut count = 0usize;
            while offset < bytes {
                let chunk = (bytes - offset).min(4096);
                segments[count] = (physical + offset as u64, chunk as u32);
                count += 1;
                offset += chunk;
            }
            let prdt = &mut table[ahci::COMMAND_TABLE_PRDT_OFFSET..];
            let Some(built) = build_prdt(&segments[..count], prdt) else {
                return Err(BlockError::InvalidArgument);
            };
            entries = built as u16;
        }

        let header = CommandHeader {
            write,
            fis_dwords: 5,
            prdt_entries: entries,
            table_physical: self.table.physical(),
        }
        .to_bytes();
        self.command_list
            .write_at(0, &header)
            .then_some(())
            .ok_or(BlockError::Io)?;
        mmio::write_fence();

        SIGNAL.completed.store(false, Ordering::Release);
        self.port_write(ahci::PORT_CI, COMMAND_SLOT);
        if !self.wait_completion() {
            warn!(target: "ahci", "command timed out on port {}", self.port);
            return Err(BlockError::Timeout);
        }

        let status = self.port_read(ahci::PORT_TFD);
        let interrupt = self.port_read(ahci::PORT_IS);
        self.port_write(ahci::PORT_IS, u32::MAX);
        if ahci::task_file_failed(interrupt, status) {
            warn!(
                target: "ahci",
                "port {} command failed: IS {:#x} TFD {:#x} SERR {:#x}",
                self.port,
                interrupt,
                status,
                self.port_read(ahci::PORT_SERR)
            );
            return Err(BlockError::Io);
        }
        Ok(())
    }

    fn identify(&mut self) -> Option<Identify> {
        self.execute(H2dFis::identify(), SECTOR_SIZE, false).ok()?;
        mmio::read_fence();
        let page = &self.data.as_slice()[..SECTOR_SIZE];
        let identify = ahci::parse_identify(page)?;
        Some(identify)
    }

    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let blocks = checked_range(lba, buf.len(), SECTOR_SIZE, self.block_count)?;
        if blocks == 0 {
            return Ok(());
        }
        let mut sector = lba;
        let mut offset = 0;
        while offset < buf.len() {
            let count = (blocks - offset / SECTOR_SIZE).min(MAX_TRANSFER_SECTORS);
            let bytes = count * SECTOR_SIZE;
            self.execute(H2dFis::read_dma_ext(sector, count as u16), bytes, false)?;
            if !self.data.read_at(0, &mut buf[offset..offset + bytes]) {
                return Err(BlockError::Io);
            }
            offset += bytes;
            sector += count as u64;
        }
        Ok(())
    }

    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        let blocks = checked_range(lba, buf.len(), SECTOR_SIZE, self.block_count)?;
        if blocks == 0 {
            return Ok(());
        }
        let mut sector = lba;
        let mut offset = 0;
        while offset < buf.len() {
            let count = (blocks - offset / SECTOR_SIZE).min(MAX_TRANSFER_SECTORS);
            let bytes = count * SECTOR_SIZE;
            if !self.data.write_at(0, &buf[offset..offset + bytes]) {
                return Err(BlockError::Io);
            }
            self.execute(H2dFis::write_dma_ext(sector, count as u16), bytes, true)?;
            offset += bytes;
            sector += count as u64;
        }
        Ok(())
    }
}

/// The MSI handler: clear this port's interrupt status and wake the waiter.
#[cfg(not(feature = "qtest-ahci-poll"))]
fn on_interrupt() {
    let base = ACTIVE_PORT.load(Ordering::Acquire);
    if base != 0 {
        mmio::write32(base + ahci::PORT_IS, u32::MAX);
    }
    mmio::write_fence();
    SIGNAL.completed.store(true, Ordering::Release);
    SIGNAL.waiters.wake_all();
}

/// Put the HBA into a known state.
fn reset_hba(registers: &IoMapping) -> bool {
    let read = |offset: u64| mmio::read32(registers.base() + offset);
    let write = |offset: u64, value: u32| mmio::write32(registers.base() + offset, value);
    let ghc = read(ahci::HBA_GHC);
    if ghc & ahci::GHC_AE == 0 {
        write(ahci::HBA_GHC, ghc | ahci::GHC_AE);
    }
    write(ahci::HBA_GHC, read(ahci::HBA_GHC) | ahci::GHC_HR);
    for _ in 0..20_000_000u32 {
        if read(ahci::HBA_GHC) & ahci::GHC_HR == 0 {
            write(ahci::HBA_GHC, read(ahci::HBA_GHC) | ahci::GHC_AE);
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

/// Trim an IDENTIFY model string to its first NUL.
fn model_str(identify: &Identify) -> &str {
    let end = identify
        .model
        .iter()
        .position(|byte| *byte == 0 || *byte == b' ')
        .unwrap_or(identify.model.len());
    core::str::from_utf8(&identify.model[..end]).unwrap_or("unknown")
}

/// Initialise the controller at PCI scan index `index`.
fn init_device(index: usize) -> bool {
    if READY.load(Ordering::Acquire) {
        // Another AHCI controller was already bound; report the match so the
        // bus log is accurate but keep the first block device.
        return true;
    }
    let Some(device) = pci::device(index) else {
        return false;
    };
    let Some(bar) = device
        .bars
        .get(5)
        .copied()
        .flatten()
        .filter(|bar| bar.is_memory())
    else {
        warn!(target: "ahci", "{}: no memory BAR5 (ABAR)", device.info.address);
        return false;
    };
    let abar_size = bar.size.max(ahci::PORT_BASE + 0x20 * ahci::PORT_STRIDE);
    let Some(registers) = mmio::ioremap(bar.base, abar_size, CacheType::Uncached) else {
        warn!(target: "ahci", "{}: cannot map ABAR", device.info.address);
        return false;
    };
    if !reset_hba(&registers) {
        warn!(target: "ahci", "{}: HBA reset did not complete", device.info.address);
        return false;
    }

    let base = registers.base();
    let capabilities = ahci::decode_capabilities(mmio::read32(base + ahci::HBA_CAP));
    let implemented = mmio::read32(base + ahci::HBA_PI);
    info!(
        target: "ahci",
        "{}: AHCI {}.{} {} port(s), {} slot(s), NCQ={}, 64-bit={}",
        device.info.address,
        capabilities.major,
        capabilities.minor,
        capabilities.ports,
        capabilities.slots,
        capabilities.ncq,
        capabilities.address_64
    );

    let Some(command_list) =
        DmaBuffer::alloc(ahci::COMMAND_LIST_ENTRIES * ahci::COMMAND_HEADER_SIZE)
    else {
        warn!(target: "ahci", "cannot allocate the command list");
        return false;
    };
    let Some(fis) = DmaBuffer::alloc(256) else {
        warn!(target: "ahci", "cannot allocate the FIS receive area");
        return false;
    };
    let Some(table) = DmaBuffer::alloc(4096) else {
        warn!(target: "ahci", "cannot allocate the command table");
        return false;
    };
    let Some(data) = DmaBuffer::alloc(MAX_TRANSFER_BYTES) else {
        warn!(target: "ahci", "cannot allocate the bounce buffer");
        return false;
    };

    let mut controller = Ahci {
        registers,
        port: 0,
        port_base: 0,
        command_list,
        fis,
        table,
        data,
        block_count: 0,
        msi: MsiKind::Legacy,
        vector: 0,
    };

    for port in 0..capabilities.ports {
        if implemented & (1 << port) == 0 {
            continue;
        }
        let offset = ahci::PORT_BASE + u64::from(port) * ahci::PORT_STRIDE;
        let status = ahci::decode_port_status(mmio::read32(base + offset + ahci::PORT_SSTS));
        if !status.present() || !status.active() {
            continue;
        }
        controller.port = port;
        controller.port_base = base + offset;

        // The signature register is only meaningful after the FIS receive
        // engine has seen the device's first D2H FIS, so the port is started
        // before the type is decided.
        if !controller.stop_port() {
            warn!(target: "ahci", "port {port}: did not stop");
            continue;
        }
        controller.port_write(ahci::PORT_CLB, controller.command_list.physical() as u32);
        controller.port_write(
            ahci::PORT_CLBU,
            (controller.command_list.physical() >> 32) as u32,
        );
        controller.port_write(ahci::PORT_FB, controller.fis.physical() as u32);
        controller.port_write(ahci::PORT_FBU, (controller.fis.physical() >> 32) as u32);
        controller.port_write(ahci::PORT_SERR, u32::MAX);
        controller.port_write(ahci::PORT_IS, u32::MAX);
        if !controller.start_port() {
            warn!(target: "ahci", "port {port}: did not start");
            let _ = controller.stop_port();
            continue;
        }
        if !controller.wait_signature() {
            warn!(target: "ahci", "port {port}: no device signature after start");
            let _ = controller.stop_port();
            continue;
        }
        let signature = controller.port_read(ahci::PORT_SIG);
        let class = ahci::decode_signature(signature);
        info!(
            target: "ahci",
            "port {}: present, speed code {}, power {}, signature {:#x} ({:?})",
            port,
            status.speed,
            status.power,
            signature,
            class
        );
        if class != Signature::Ata {
            let _ = controller.stop_port();
            continue;
        }

        let Some(identify) = controller.identify() else {
            warn!(target: "ahci", "port {port}: IDENTIFY failed");
            let _ = controller.stop_port();
            continue;
        };
        if identify.logical_sector_size != SECTOR_SIZE as u32 {
            warn!(
                target: "ahci",
                "port {}: unsupported logical sector size {}",
                port,
                identify.logical_sector_size
            );
            let _ = controller.stop_port();
            continue;
        }
        controller.block_count = identify.sectors;

        // Optional MSI. The poll in `wait_completion` is the fallback and is
        // selected by the test-only build that hides the capability.
        #[cfg(not(feature = "qtest-ahci-poll"))]
        if let Some(vector) = pci::allocate_vector() {
            if pci::register_handler(vector, on_interrupt) {
                if let Some(kind) = pci::enable_msi(&device, vector) {
                    controller.msi = kind;
                    controller.vector = vector;
                    ACTIVE_PORT.store(controller.port_base, Ordering::Release);
                    controller.port_write(ahci::PORT_IE, PORT_INTERRUPTS);
                    controller.write32(
                        ahci::HBA_GHC,
                        controller.read32(ahci::HBA_GHC) | ahci::GHC_IE,
                    );
                }
            }
        }

        let sectors = controller.block_count;
        let msi = controller.msi.as_str();
        let vector = controller.vector;
        let model = model_str(&identify);
        info!(
            target: "ahci",
            "ready: port {} model '{}', {} sectors ({} MiB), LBA48={}, {} vector {:#x}",
            port,
            model,
            sectors,
            (u128::from(sectors) * SECTOR_SIZE as u128 / (1024 * 1024)) as u64,
            identify.lba48,
            msi,
            vector
        );
        crate::kprintln!(
            "QTEST: ahci ready blocks={} block_size={} port={} irq={}",
            sectors,
            SECTOR_SIZE,
            port,
            msi
        );
        *INSTANCE.lock() = Some(controller);
        READY.store(true, Ordering::Release);
        return true;
    }

    info!(target: "ahci", "{}: no ATA device on an active link", device.info.address);
    false
}

/// The driver object registered with the PCI bus.
pub struct AhciDriver;

static DRIVER: AhciDriver = AhciDriver;

impl Driver for AhciDriver {
    fn name(&self) -> &'static str {
        "ahci"
    }

    fn device_match(&self) -> DeviceMatch {
        // Mass storage, SATA, AHCI programming interface. Class-code matching
        // covers ICH9, AMD, and third-party HBAs.
        DeviceMatch {
            vendor: None,
            device: None,
            class: Some(0x01),
            subclass: Some(0x06),
            prog_if: Some(0x01),
        }
    }

    fn attach(&self, device: &DeviceInfo) -> bool {
        init_device(device.index)
    }
}

/// The registered driver.
pub fn driver() -> &'static dyn Driver {
    &DRIVER
}

/// The `BlockDevice` implementation.
pub struct AhciBlockDevice;

static BLOCK: AhciBlockDevice = AhciBlockDevice;

impl BlockDevice for AhciBlockDevice {
    fn block_size(&self) -> usize {
        SECTOR_SIZE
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
            2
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
            2
        );
        let mut guard = INSTANCE.lock();
        let device = guard.as_mut().ok_or(BlockError::NotReady)?;
        device.write_blocks(lba, buf)
    }

    fn flush(&self) -> Result<(), BlockError> {
        let mut guard = INSTANCE.lock();
        let device = guard.as_mut().ok_or(BlockError::NotReady)?;
        device.execute(H2dFis::flush_cache_ext(), 0, false)
    }
}

/// The block device, if an AHCI port initialised.
pub fn block_device() -> Option<&'static dyn BlockDevice> {
    if READY.load(Ordering::Acquire) {
        Some(&BLOCK)
    } else {
        None
    }
}

#[cfg(feature = "qtest-ahci")]
/// Exercise the device: a pattern at LBA 0, then 1000 random sectors.
///
/// Every write is read back and compared. The random sequence is a
/// deterministic LCG so a failure is reproducible from the printed iteration.
pub fn self_test() -> bool {
    let Some(device) = block_device() else {
        return false;
    };
    let count = device.block_count();
    if count < 2 {
        warn!(target: "ahci", "device too small for the self-test");
        return false;
    }
    let mut sector = [0u8; SECTOR_SIZE];
    for (index, byte) in sector.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(29).wrapping_add(3);
    }
    if device.write_blocks(0, &sector).is_err() || device.flush().is_err() {
        warn!(target: "ahci", "pattern write/flush failed");
        return false;
    }
    let mut readback = [0u8; SECTOR_SIZE];
    if device.read_blocks(0, &mut readback).is_err() || readback != sector {
        warn!(target: "ahci", "pattern read-back mismatch");
        return false;
    }

    // A multi-sector transfer forces more than one PRDT entry.
    let mut block = alloc::vec![0u8; 16 * SECTOR_SIZE];
    for (index, byte) in block.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(7).wrapping_add(11);
    }
    if device.write_blocks(1, &block).is_err() {
        warn!(target: "ahci", "multi-sector write failed");
        return false;
    }
    let mut block_read = alloc::vec![0u8; block.len()];
    if device.read_blocks(1, &mut block_read).is_err() || block_read != block {
        warn!(target: "ahci", "multi-sector read-back mismatch");
        return false;
    }

    let mut state = 0x0F1E_2D3C_4B5A_6978u64;
    let usable = count.min(1 << 20);
    for iteration in 0..1000u64 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let lba = state % usable;
        let tag = (state >> 32) as u8 ^ iteration as u8;
        for (index, byte) in sector.iter_mut().enumerate() {
            *byte = tag.wrapping_add(index as u8).wrapping_mul(19);
        }
        if device.write_blocks(lba, &sector).is_err() {
            warn!(target: "ahci", "random write failed at iteration {iteration} lba {lba}");
            return false;
        }
        readback.fill(0);
        if device.read_blocks(lba, &mut readback).is_err() || readback != sector {
            warn!(target: "ahci", "random verify failed at iteration {iteration} lba {lba}");
            return false;
        }
    }
    if device.flush().is_err() {
        warn!(target: "ahci", "final flush failed");
        return false;
    }
    crate::kprintln!("QTEST: ahci ok sectors=1000");
    true
}
