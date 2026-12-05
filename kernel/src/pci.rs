//! PCIe ECAM enumeration, BAR sizing, MSI/MSI-X setup, and driver probing.
//!
//! Configuration space comes from the ACPI MCFG ECAM window when firmware
//! provides one, and from the legacy `0xCF8`/`0xCFC` pair otherwise. Each bus is
//! mapped lazily (1 MiB, uncached) so the 256-bus QEMU window costs only the
//! buses that actually exist. Bridges are followed recursively with a visited
//! set and a depth bound.
//!
//! BARs are sized with the probe-write-restore sequence: memory decode is
//! disabled, all ones are written, the writable mask is read, and the original
//! value is restored. Both halves of a 64-bit BAR are written together.
//!
//! MSI and MSI-X deliver a vector straight to the boot processor's local APIC.
//! Legacy INTx is reported as [`MsiKind::Legacy`]; the block drivers then poll
//! with a timeout rather than depending on an unprogrammed I/O APIC pin.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_pci::{
    class_name, subclass_name, vendor_name, Address, Bar, ConfigSpace, DeviceInfo, Driver,
    DriverRegistry, EcamRegion,
};

use crate::acpi::AcpiInfo;
use crate::apic;
use crate::cpu;
use crate::mmio::{self, CacheType, IoMapping};

/// First interrupt vector handed out to PCI devices.
pub const FIRST_DEVICE_VECTOR: u8 = 0x50;
/// One past the last device vector.
pub const LAST_DEVICE_VECTOR: u8 = 0x60;
/// MSI message address base (physical destination, fixed delivery, edge).
const MSI_ADDRESS_BASE: u32 = 0xFEE0_0000;
/// Command register: I/O space enable.
const COMMAND_IO: u16 = 1 << 0;
/// Command register: memory space enable.
const COMMAND_MEMORY: u16 = 1 << 1;
/// Command register: bus-master enable (DMA).
const COMMAND_BUS_MASTER: u16 = 1 << 2;

/// One enumerated function and the state drivers need.
#[derive(Clone, Copy, Debug)]
pub struct Device {
    /// Identification and location.
    pub info: DeviceInfo,
    /// Command register after enabling decode and bus mastering.
    #[cfg_attr(not(feature = "selftest"), allow(dead_code))] // read by Debug/self-tests
    pub command: u16,
    /// Sized BARs; slot `i` is `None` for an empty or consumed slot.
    pub bars: [Option<Bar>; 6],
    /// MSI capability offset, if present.
    pub msi_offset: Option<u8>,
    /// MSI-X capability offset, if present.
    pub msix_offset: Option<u8>,
    /// Legacy interrupt line.
    pub irq_line: u8,
}

/// The interrupt mechanism a device ended up using.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsiKind {
    /// MSI-X table entry programmed.
    Msix,
    /// MSI capability programmed.
    Msi,
    /// No message interrupt; the caller must poll or use INTx.
    Legacy,
}

impl MsiKind {
    /// A short name for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            MsiKind::Msix => "MSI-X",
            MsiKind::Msi => "MSI",
            MsiKind::Legacy => "legacy INTx",
        }
    }
}

/// A lazily mapped ECAM window.
struct Ecam {
    region: EcamRegion,
    /// One `IoMapping` per bus, or `None` when that bus has not been touched.
    buses: Vec<Option<IoMapping>>,
}

/// ECAM windows from the MCFG table.
static ECAM: IrqSpinLock<Vec<Ecam>> = IrqSpinLock::new(Vec::new());
/// Enumerated devices, indexed by `DeviceInfo::index`.
static DEVICES: IrqSpinLock<Vec<Device>> = IrqSpinLock::new(Vec::new());
/// Registered drivers, in match-priority order.
static DRIVERS: IrqSpinLock<Vec<&'static dyn Driver>> = IrqSpinLock::new(Vec::new());
/// Successful driver bindings, for diagnostics.
static ATTACHMENTS: IrqSpinLock<Vec<(centaur_pci::Address, &'static str)>> =
    IrqSpinLock::new(Vec::new());
/// Next device vector.
static NEXT_VECTOR: AtomicU8 = AtomicU8::new(FIRST_DEVICE_VECTOR);
/// Device interrupt handlers, indexed by `vector - FIRST_DEVICE_VECTOR`.
static HANDLERS: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];

/// Enumerate PCI and log an lspci-style table.
///
/// Returns `false` when no configuration mechanism is available or no device
/// answered. A platform with no PCI is not fatal; the kernel continues without
/// device drivers.
pub fn init(acpi: &AcpiInfo) -> bool {
    let mut regions = Vec::new();
    for entry in acpi.mcfg.iter().flatten() {
        if let Some(region) = EcamRegion::new(
            entry.base_address,
            entry.pci_segment,
            entry.start_bus,
            entry.end_bus,
        ) {
            let mut buses = Vec::with_capacity(region.bus_count() as usize);
            buses.resize_with(region.bus_count() as usize, || None);
            regions.push(Ecam { region, buses });
        }
    }
    let using_ecam = !regions.is_empty();
    if using_ecam {
        info!(
            target: "pci",
            "using {} ECAM region(s) from MCFG",
            regions.len()
        );
    } else {
        warn!(target: "pci", "no MCFG; falling back to legacy 0xCF8/0xCFC access");
    }
    *ECAM.lock() = regions;

    let mut visited = [false; 256];
    let mut devices = Vec::new();
    scan_bus(0, 0, &mut visited, &mut devices);
    if devices.is_empty() {
        warn!(target: "pci", "no PCI functions found");
        *DEVICES.lock() = devices;
        return false;
    }

    log_table(&devices);
    let bridges = devices
        .iter()
        .filter(|device| device.info.header.is_bridge())
        .count();
    let msix = devices
        .iter()
        .filter(|device| device.msix_offset.is_some())
        .count();
    info!(
        target: "pci",
        "{} function(s), {} bridge(s), {} with MSI-X, {} ECAM region(s)",
        devices.len(),
        bridges,
        msix,
        ECAM.lock().len(),
    );
    *DEVICES.lock() = devices;
    true
}

/// Enumerate every function on `bus`, recursing through bridges.
fn scan_bus(bus: u8, depth: u8, visited: &mut [bool; 256], devices: &mut Vec<Device>) {
    if depth > 8 || visited[usize::from(bus)] {
        return;
    }
    visited[usize::from(bus)] = true;

    for device in 0..32u8 {
        let Some(function_zero) = Address::new(0, bus, device, 0) else {
            continue;
        };
        if read16(function_zero, 0x00) == 0xFFFF {
            continue;
        }
        let header = read8(function_zero, 0x0E);
        let functions = if header & 0x80 != 0 { 8 } else { 1 };
        for function in 0..functions {
            let Some(address) = Address::new(0, bus, device, function) else {
                continue;
            };
            if function > 0 && read16(address, 0x00) == 0xFFFF {
                continue;
            }
            if let Some(scanned) = scan_function(address, devices.len()) {
                let bridge = scanned.info.header.is_bridge();
                let (secondary, subordinate) = if bridge {
                    (read8(address, 0x19), read8(address, 0x1A))
                } else {
                    (0, 0)
                };
                devices.push(scanned);
                if bridge && secondary != 0 && secondary <= subordinate {
                    scan_bus(secondary, depth + 1, visited, devices);
                }
            }
        }
    }
}

/// Read, size, and enable one function.
fn scan_function(address: Address, index: usize) -> Option<Device> {
    let vendor_id = read16(address, 0x00);
    if vendor_id == 0xFFFF {
        return None;
    }
    let device_id = read16(address, 0x02);
    let command = read16(address, 0x04);
    let config = config_space(address);

    let bars = probe_bars(address);
    let has_memory = bars.iter().flatten().any(|bar| bar.is_memory());
    let has_io = bars.iter().flatten().any(|bar| !bar.is_memory());
    let mut new_command = command | COMMAND_BUS_MASTER;
    if has_memory {
        new_command |= COMMAND_MEMORY;
    }
    if has_io {
        new_command |= COMMAND_IO;
    }
    write16(address, 0x04, new_command);

    let space = ConfigSpace::new(&config);
    Some(Device {
        info: DeviceInfo {
            index,
            address,
            vendor_id,
            device_id,
            class: space.class(),
            subclass: space.subclass(),
            prog_if: space.prog_if(),
            revision: space.revision(),
            header: space.header_kind(),
        },
        command: new_command,
        bars,
        msi_offset: space.msi().map(|capability| capability.offset),
        msix_offset: space.msix().map(|capability| capability.offset),
        irq_line: space.interrupt_line(),
    })
}

/// Size all BARs with the probe-write-restore sequence.
fn probe_bars(address: Address) -> [Option<Bar>; 6] {
    let command = read16(address, 0x04);
    // Decode must be off while the BARs contain all ones.
    write16(address, 0x04, command & !(COMMAND_IO | COMMAND_MEMORY));

    let mut bars = [None; 6];
    let mut index = 0usize;
    while index < 6 {
        let original_low = read32(address, (0x10 + index * 4) as u16);
        if original_low == 0 {
            index += 1;
            continue;
        }
        if original_low & 1 != 0 {
            write32(address, (0x10 + index * 4) as u16, 0xFFFF_FFFF);
            let mask = read32(address, (0x10 + index * 4) as u16);
            write32(address, (0x10 + index * 4) as u16, original_low);
            bars[index] = Bar::decode(index, original_low, 0, mask, 0);
            index += 1;
            continue;
        }

        let kind = (original_low >> 1) & 0x3;
        if kind == 2 && index < 5 {
            let high_offset = (0x10 + (index + 1) * 4) as u16;
            let original_high = read32(address, high_offset);
            write32(address, (0x10 + index * 4) as u16, 0xFFFF_FFFF);
            write32(address, high_offset, 0xFFFF_FFFF);
            let mask_low = read32(address, (0x10 + index * 4) as u16);
            let mask_high = read32(address, high_offset);
            write32(address, (0x10 + index * 4) as u16, original_low);
            write32(address, high_offset, original_high);
            bars[index] = Bar::decode(index, original_low, original_high, mask_low, mask_high);
            index += 2;
        } else {
            write32(address, (0x10 + index * 4) as u16, 0xFFFF_FFFF);
            let mask = read32(address, (0x10 + index * 4) as u16);
            write32(address, (0x10 + index * 4) as u16, original_low);
            bars[index] = Bar::decode(index, original_low, 0, mask, 0);
            index += 1;
        }
    }

    write16(address, 0x04, command);
    bars
}

/// Log every function in an lspci-like table.
fn log_table(devices: &[Device]) {
    info!(target: "pci", "BDF      vendor:device class            description");
    for device in devices {
        let info = &device.info;
        let bars: Vec<alloc::string::String> = device
            .bars
            .iter()
            .flatten()
            .map(|bar| alloc::format!("{bar}"))
            .collect();
        info!(
            target: "pci",
            "{} {:04x}:{:04x} {:02x}{:02x}{:02x} {:<8} {} {} irq {} [{}]",
            info.address,
            info.vendor_id,
            info.device_id,
            info.class,
            info.subclass,
            info.prog_if,
            vendor_name(info.vendor_id),
            class_name(info.class),
            subclass_name(info.class, info.subclass),
            device.irq_line,
            bars.join(", "),
        );
        let features = match (device.msi_offset, device.msix_offset) {
            (_, Some(offset)) => alloc::format!("MSI-X cap @ {offset:#x}"),
            (Some(offset), None) => alloc::format!("MSI cap @ {offset:#x}"),
            (None, None) => alloc::string::String::from("no MSI"),
        };
        info!(target: "pci", "         {features}");
    }
}

/// Configuration-space read of one byte.
pub fn read8(address: Address, offset: u16) -> u8 {
    let word = read32(address, offset & !0x3);
    (word >> ((offset & 0x3) * 8)) as u8
}

/// Configuration-space read of one 16-bit word.
pub fn read16(address: Address, offset: u16) -> u16 {
    let word = read32(address, offset & !0x3);
    (word >> ((offset & 0x2) * 8)) as u16
}

/// Configuration-space read of one 32-bit word.
pub fn read32(address: Address, offset: u16) -> u32 {
    if let Some(pointer) = ecam_pointer(address, offset) {
        // SAFETY: `ecam_pointer` returns the uncached mapping of this
        // function's ECAM page plus a bounded register offset.
        return mmio::read32(pointer);
    }
    legacy_read32(address, offset)
}

/// Configuration-space write of one 16-bit word.
pub fn write16(address: Address, offset: u16, value: u16) {
    let aligned = offset & !0x3;
    let word = read32(address, aligned);
    let shift = (offset & 0x2) * 8;
    let word = (word & !(0xFFFF << shift)) | (u32::from(value) << shift);
    write32(address, aligned, word);
}

/// Configuration-space write of one 32-bit word.
pub fn write32(address: Address, offset: u16, value: u32) {
    if let Some(pointer) = ecam_pointer(address, offset) {
        // SAFETY: as in `read32`.
        mmio::write32(pointer, value);
        return;
    }
    legacy_write32(address, offset, value);
}

/// Resolve an ECAM register pointer, mapping the bus on first use.
fn ecam_pointer(address: Address, register: u16) -> Option<u64> {
    if register >= 4096 {
        return None;
    }
    let mut regions = ECAM.lock();
    for region in regions.iter_mut() {
        let bounds = &region.region;
        if address.segment != bounds.segment
            || address.bus < bounds.start_bus
            || address.bus > bounds.end_bus
        {
            continue;
        }
        let bus_index = usize::from(address.bus - bounds.start_bus);
        if region.buses[bus_index].is_none() {
            let physical = bounds.base_address + (bus_index as u64) * (1 << 20);
            let mapping = mmio::ioremap(physical, 1 << 20, CacheType::Uncached)?;
            region.buses[bus_index] = Some(mapping);
        }
        let base = region.buses[bus_index].as_ref()?.base();
        let offset = (u64::from(address.device) << 15)
            | (u64::from(address.function) << 12)
            | u64::from(register);
        return base.checked_add(offset);
    }
    None
}

/// Read through the legacy configuration mechanism.
fn legacy_read32(address: Address, offset: u16) -> u32 {
    let register = (offset & 0xFC) as u8;
    cpu::outl(0xCF8, address.cf8(register));
    cpu::inl(0xCFC)
}

/// Write through the legacy configuration mechanism.
fn legacy_write32(address: Address, offset: u16, value: u32) {
    let register = (offset & 0xFC) as u8;
    cpu::outl(0xCF8, address.cf8(register));
    cpu::outl(0xCFC, value);
}

/// Copy the first 256 bytes of configuration space.
pub fn config_space(address: Address) -> [u8; 256] {
    let mut bytes = [0u8; 256];
    for index in 0..64 {
        let word = read32(address, (index * 4) as u16);
        bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    bytes
}

/// A snapshot of all enumerated functions.
pub fn device_infos() -> Vec<DeviceInfo> {
    DEVICES.lock().iter().map(|device| device.info).collect()
}

/// One enumerated function by scan index.
pub fn device(index: usize) -> Option<Device> {
    DEVICES.lock().get(index).copied()
}

/// Register a driver. Call before [`probe_drivers`]; registration order is
/// match priority.
pub fn register_driver(driver: &'static dyn Driver) {
    DRIVERS.lock().push(driver);
}

/// Offer every enumerated function to the registered drivers.
///
/// Returns the number of successful attachments.
pub fn probe_drivers() -> usize {
    let devices = device_infos();
    let drivers = DRIVERS.lock().clone();
    let mut registry = DriverRegistry::new();
    for driver in &drivers {
        registry.register(*driver);
    }
    let attached = registry.probe_all(&devices);
    {
        let mut bindings = ATTACHMENTS.lock();
        bindings.clear();
        for attachment in &attached {
            bindings.push((attachment.address, attachment.driver));
        }
    }
    for attachment in &attached {
        info!(
            target: "driver",
            "{} attached to {}",
            attachment.driver,
            attachment.address
        );
    }
    attached.len()
}

/// The driver bound to `address`, if any.
pub fn driver_for(address: centaur_pci::Address) -> Option<&'static str> {
    ATTACHMENTS
        .lock()
        .iter()
        .find(|(bound, _)| *bound == address)
        .map(|(_, driver)| *driver)
}

/// Allocate one interrupt vector for a device.
pub fn allocate_vector() -> Option<u8> {
    let vector = NEXT_VECTOR.fetch_add(1, Ordering::AcqRel);
    if vector < LAST_DEVICE_VECTOR {
        Some(vector)
    } else {
        warn!(target: "pci", "out of device vectors");
        None
    }
}

/// Register the handler for a device vector.
pub fn register_handler(vector: u8, handler: fn()) -> bool {
    if !(FIRST_DEVICE_VECTOR..LAST_DEVICE_VECTOR).contains(&vector) {
        return false;
    }
    HANDLERS[usize::from(vector - FIRST_DEVICE_VECTOR)].store(handler as usize, Ordering::Release);
    true
}

/// Dispatch a device vector, returning `false` when it has no handler.
pub fn dispatch_vector(vector: u8) -> bool {
    if !(FIRST_DEVICE_VECTOR..LAST_DEVICE_VECTOR).contains(&vector) {
        return false;
    }
    let pointer = HANDLERS[usize::from(vector - FIRST_DEVICE_VECTOR)].load(Ordering::Acquire);
    if pointer == 0 {
        return false;
    }
    // SAFETY: `register_handler` only stores the address of a `fn()`; function
    // pointers are non-null and stay valid for the kernel's lifetime.
    let handler: fn() = unsafe { core::mem::transmute(pointer) };
    handler();
    true
}

/// Program MSI-X (preferred) or MSI for `device` to deliver `vector`.
///
/// The vector must already have a handler registered. Returns the mechanism
/// actually enabled, or `None` when the capability table was unusable.
pub fn enable_msi(device: &Device, vector: u8) -> Option<MsiKind> {
    if crate::bootopts::nomsi() {
        return None;
    }
    let config = config_space(device.info.address);
    let space = ConfigSpace::new(&config);
    let message_address = MSI_ADDRESS_BASE | ((apic::id() & 0xFF) << 12);

    if let Some(capability) = space.msix() {
        let bar = device
            .bars
            .get(usize::from(capability.table_bir))
            .copied()
            .flatten();
        let Some(bar) = bar.filter(Bar::is_memory) else {
            warn!(
                target: "pci",
                "{}: MSI-X table BAR {} is not a memory BAR",
                device.info.address,
                capability.table_bir
            );
            return None;
        };
        let physical = bar.base + u64::from(capability.table_offset);
        let size = u64::from(capability.table_size) * 16;
        let Some(mapping) = mmio::ioremap(physical, size, CacheType::Uncached) else {
            warn!(target: "pci", "{}: cannot map MSI-X table", device.info.address);
            return None;
        };
        let table = mapping.base();
        for entry in 0..u64::from(capability.table_size) {
            let at = table + entry * 16;
            mmio::write32(at, message_address);
            mmio::write32(at + 4, 0);
            mmio::write32(at + 8, u32::from(vector));
            mmio::write32(at + 12, 0); // unmasked
        }
        mmio::write_fence();
        if mmio::read32(table + 8) != u32::from(vector) {
            warn!(target: "pci", "{}: MSI-X table readback failed", device.info.address);
            return None;
        }
        let control = read16(device.info.address, u16::from(capability.offset) + 2);
        let control = (control & !(1 << 14)) | (1 << 15);
        write16(
            device.info.address,
            u16::from(capability.offset) + 2,
            control,
        );
        mmio::read_fence();
        info!(
            target: "pci",
            "{}: MSI-X enabled, {} vector(s) -> vector {:#x}",
            device.info.address,
            capability.table_size,
            vector
        );
        return Some(MsiKind::Msix);
    }

    if let Some(capability) = space.msi() {
        let base = u16::from(capability.offset);
        write32(device.info.address, base + 4, message_address);
        let control = if capability.address_64 {
            write32(device.info.address, base + 8, 0);
            read16(device.info.address, base + 2) | 1
        } else {
            read16(device.info.address, base + 2) | 1
        };
        let data_offset = if capability.address_64 {
            base + 12
        } else {
            base + 8
        };
        write32(device.info.address, data_offset, u32::from(vector));
        write16(device.info.address, base + 2, control);
        info!(
            target: "pci",
            "{}: MSI enabled -> vector {:#x}",
            device.info.address,
            vector
        );
        return Some(MsiKind::Msi);
    }

    warn!(
        target: "pci",
        "{}: no MSI/MSI-X capability; using {}",
        device.info.address,
        MsiKind::Legacy.as_str()
    );
    Some(MsiKind::Legacy)
}

/// Validate that enumeration produced plausible devices.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let devices = DEVICES.lock();
    if devices.is_empty() {
        return false;
    }
    let mut passed = true;
    for device in devices.iter() {
        passed &= device.info.vendor_id != 0xFFFF;
        for bar in device.bars.iter().flatten() {
            passed &= bar.size != 0;
            passed &= bar.size.is_power_of_two();
        }
    }
    let bridges = devices
        .iter()
        .filter(|device| device.info.header.is_bridge())
        .count();
    let bus_master = devices
        .iter()
        .filter(|device| device.command & COMMAND_BUS_MASTER != 0)
        .count();
    if passed {
        crate::kqtest!(
            "QTEST: pci ok devices={} bridges={} bus_master={}",
            devices.len(),
            bridges,
            bus_master
        );
    }
    passed
}
