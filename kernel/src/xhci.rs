//! xHCI controller, USB enumeration, and boot-protocol HID.
//!
//! One controller is reset, its DCBAA and command/event rings are installed in
//! contiguous DMA pages, and each root port with a connected device is given a
//! slot. Control transfers read the device and configuration descriptors, set
//! the configuration, switch a HID interface to boot protocol, and configure
//! its interrupt IN endpoint.
//!
//! Completions are polled: the event ring is drained from the timer tick and
//! from the synchronous command/control wait loops. No MSI/MSI-X is enabled, so
//! the driver does not depend on interrupt delivery and does not take a sleep
//! lock in interrupt context. Keyboard and mouse reports are decoded by
//! `centaur-usb` and injected into the shared [`crate::input`] queue, so
//! userland sees USB and PS/2 events through the same capability.
//!
//! Hubs are detected and logged but their downstream ports are not traversed;
//! the qtest devices attach directly to root ports.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use centaur_input::Event as InputEvent;
use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_pci::{DeviceInfo, DeviceMatch, Driver};
use centaur_usb::{
    self as usb, HidKind, KeyboardState, Trb, CC_SHORT_PACKET, CC_SUCCESS, EVENT_COMMAND_COMPLETE,
    EVENT_TRANSFER, PORTSC_CHANGE_BITS, PORTSC_PP, PORTSC_PR, PORTSC_PRC, SPEED_FULL, SPEED_HIGH,
    SPEED_LOW,
};

use crate::dma::DmaBuffer;
use crate::mmio::{self, CacheType, IoMapping};
use crate::pci;

/// Operational register: USB command.
const OP_USBCMD: u64 = 0x00;
/// Operational register: USB status.
const OP_USBSTS: u64 = 0x04;
/// Operational register: command ring control.
const OP_CRCR: u64 = 0x18;
/// Operational register: device context base address array pointer.
const OP_DCBAAP: u64 = 0x30;
/// Operational register: maximum device slots.
const OP_CONFIG: u64 = 0x38;
/// First port status/control register.
const OP_PORTSC: u64 = 0x400;
/// Port register stride.
const PORT_STRIDE: u64 = 0x10;
/// Interrupter 0 offset inside the runtime region.
const IR0: u64 = 0x20;
/// Interrupter register: event ring segment table size.
const IR_ERSTSZ: u64 = 0x08;
/// Interrupter register: event ring segment table base.
const IR_ERSTBA: u64 = 0x10;
/// Interrupter register: event ring dequeue pointer.
const IR_ERDP: u64 = 0x18;

/// `USBCMD.RS`.
const USBCMD_RS: u32 = 1 << 0;
/// `USBCMD.HCRST`.
const USBCMD_HCRST: u32 = 1 << 1;
/// `USBSTS.HCH`.
const USBSTS_HCH: u32 = 1 << 0;
/// `USBSTS.CNR`.
const USBSTS_CNR: u32 = 1 << 11;

/// TRB entries in the command ring.
const COMMAND_TRBS: usize = 64;
/// TRB entries in an endpoint ring.
const ENDPOINT_TRBS: usize = 64;
/// TRB entries in the event ring.
const EVENT_TRBS: usize = 256;
/// Control data buffer size.
const CONTROL_BYTES: usize = 512;
/// Largest number of root-port devices kept.
const MAX_DEVICES: usize = 8;

/// Number of HID key transitions decoded from USB reports.
static KEYBOARD_EVENTS: AtomicU64 = AtomicU64::new(0);
/// Number of HID mouse reports decoded from USB.
static MOUSE_EVENTS: AtomicU64 = AtomicU64::new(0);
/// Number of non-zero mouse movements decoded from USB.
static MOUSE_MOVED: AtomicU64 = AtomicU64::new(0);
/// Enumerated device count, keyboard count, and mouse count for diagnostics.
static DEVICE_COUNT: AtomicU64 = AtomicU64::new(0);
static KEYBOARD_COUNT: AtomicU64 = AtomicU64::new(0);
static MOUSE_COUNT: AtomicU64 = AtomicU64::new(0);
/// Whether at least one HID device is bound.
static READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The live controller.
static INSTANCE: IrqSpinLock<Option<Xhci>> = IrqSpinLock::new(None);

/// A TRB producer ring with a Link TRB in the last slot.
struct Ring {
    buffer: DmaBuffer,
    entries: usize,
    index: usize,
    cycle: bool,
}

impl Ring {
    fn new(entries: usize) -> Option<Self> {
        let buffer = DmaBuffer::alloc(entries * usb::TRB_SIZE)?;
        Some(Self {
            buffer,
            entries,
            index: 0,
            cycle: true,
        })
    }

    fn physical(&self) -> u64 {
        self.buffer.physical()
    }

    fn entry_physical(&self, index: usize) -> u64 {
        self.buffer.physical() + (index * usb::TRB_SIZE) as u64
    }

    fn write(&mut self, index: usize, trb: Trb, cycle: bool) {
        let offset = index * usb::TRB_SIZE;
        let _ = self
            .buffer
            .write_at(offset, &trb.with_cycle(cycle).to_bytes());
    }

    /// Append one TRB and return its physical address.
    ///
    /// The last entry is a Link TRB; wrapping rewrites it with the current
    /// cycle before toggling so the controller follows the ring.
    fn push(&mut self, trb: Trb) -> u64 {
        let last = self.entries - 1;
        if self.index == last {
            self.write(last, usb::link(self.buffer.physical(), true), self.cycle);
            self.cycle = !self.cycle;
            self.index = 0;
        }
        let physical = self.entry_physical(self.index);
        self.write(self.index, trb, self.cycle);
        self.index += 1;
        physical
    }
}

/// A completion-event consumer ring.
struct EventRing {
    buffer: DmaBuffer,
    entries: usize,
    index: usize,
    cycle: bool,
}

impl EventRing {
    fn new(entries: usize) -> Option<Self> {
        let buffer = DmaBuffer::alloc(entries * usb::TRB_SIZE)?;
        Some(Self {
            buffer,
            entries,
            index: 0,
            cycle: true,
        })
    }

    fn physical(&self) -> u64 {
        self.buffer.physical()
    }

    fn dequeue_physical(&self) -> u64 {
        self.buffer.physical() + (self.index * usb::TRB_SIZE) as u64
    }

    fn pop(&mut self) -> Option<usb::Event> {
        let offset = self.index * usb::TRB_SIZE;
        let bytes = &self.buffer.as_slice()[offset..offset + usb::TRB_SIZE];
        let control = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        if (control & 1 != 0) != self.cycle {
            return None;
        }
        let event = usb::parse_event(bytes);
        self.index += 1;
        if self.index == self.entries {
            self.index = 0;
            self.cycle = !self.cycle;
        }
        event
    }
}

/// One enumerated USB device.
struct Device {
    slot: u8,
    dci: u8,
    kind: Option<HidKind>,
    ep0: Ring,
    interrupt_ring: Ring,
    control: DmaBuffer,
    report: DmaBuffer,
    _device_context: DmaBuffer,
    input_context: DmaBuffer,
    keyboard: KeyboardState,
}

/// The live xHCI controller.
struct Xhci {
    registers: IoMapping,
    operational: u64,
    runtime: u64,
    doorbell: u64,
    /// Bytes per slot/endpoint context (32 or 64).
    context_size: usize,
    dcbaa: DmaBuffer,
    command: Ring,
    events: EventRing,
    erst: DmaBuffer,
    devices: Vec<Device>,
    command_event: Option<usb::Event>,
    control_event: Option<usb::Event>,
    keyboards: usize,
    mice: usize,
}

impl Xhci {
    fn read32(&self, offset: u64) -> u32 {
        mmio::read32(self.registers.base() + offset)
    }

    fn write32(&self, offset: u64, value: u32) {
        mmio::write32(self.registers.base() + offset, value);
    }

    fn write64(&self, offset: u64, value: u64) {
        mmio::write64(self.registers.base() + offset, value);
    }

    fn doorbell(&self, slot: u8, endpoint: u8) {
        self.write32(self.doorbell + u64::from(slot) * 4, u32::from(endpoint));
    }

    /// Drain the event ring. HID reports are decoded and re-armed here.
    fn poll(&mut self) {
        let mut any = false;
        while let Some(event) = self.events.pop() {
            any = true;
            match event.kind {
                EVENT_COMMAND_COMPLETE => self.command_event = Some(event),
                EVENT_TRANSFER => {
                    if event.endpoint == 1 {
                        self.control_event = Some(event);
                    } else {
                        self.handle_hid(event);
                    }
                }
                _ => {}
            }
        }
        if any {
            let dequeue = self.events.dequeue_physical() | (1 << 3); // EHB
            self.write64(self.runtime + IR0 + IR_ERDP, dequeue);
        }
    }

    fn handle_hid(&mut self, event: usb::Event) {
        let Some(index) = self
            .devices
            .iter()
            .position(|device| device.slot == event.slot && device.dci == event.endpoint)
        else {
            return;
        };
        // Transfer events carry the residual length; the request was 8 bytes.
        let transferred = 8usize.saturating_sub(event.length as usize).min(64);
        if event.code != CC_SUCCESS && event.code != CC_SHORT_PACKET {
            return;
        }
        let device = &mut self.devices[index];
        match device.kind {
            Some(HidKind::Keyboard) => {
                let mut count = 0usize;
                let report = &device.report.as_slice()[..transferred.min(8)];
                device.keyboard.decode(report, |event| {
                    crate::input::inject_event(InputEvent::Key(event));
                    count += 1;
                });
                if count != 0 {
                    KEYBOARD_EVENTS.fetch_add(count as u64, Ordering::Relaxed);
                }
            }
            Some(HidKind::Mouse) => {
                if let Some(mouse) =
                    usb::decode_mouse(&device.report.as_slice()[..transferred.min(3)])
                {
                    if mouse.dx != 0 || mouse.dy != 0 {
                        MOUSE_MOVED.fetch_add(1, Ordering::Relaxed);
                    }
                    crate::input::inject_event(InputEvent::Mouse(mouse));
                    MOUSE_EVENTS.fetch_add(1, Ordering::Relaxed);
                }
            }
            None => {}
        }
        // Re-arm the interrupt IN endpoint.
        let slot = device.slot;
        let dci = device.dci;
        let physical = device.report.physical();
        device.interrupt_ring.push(usb::normal(physical, 8, true));
        self.doorbell(slot, dci);
    }

    /// Run one command and wait for its completion event.
    fn command(&mut self, trb: Trb) -> Result<usb::Event, u8> {
        let physical = self.command.push(trb);
        self.doorbell(0, 0);
        for _ in 0..20_000_000u32 {
            self.poll();
            if let Some(event) = self.command_event.take() {
                if event.parameter == physical {
                    if event.code == CC_SUCCESS {
                        return Ok(event);
                    }
                    return Err(event.code);
                }
            }
            core::hint::spin_loop();
        }
        Err(0xFF)
    }

    /// Issue one control transfer on endpoint 0 of `device_index`.
    ///
    /// Data is read from or written to the device's control buffer.
    fn control(
        &mut self,
        device_index: usize,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
    ) -> Option<usize> {
        let slot = self.devices[device_index].slot;
        let data_physical = self.devices[device_index].control.physical();
        let direction_in = request_type & usb::DIR_IN != 0 && length != 0;
        let transfer_type = if length == 0 {
            0
        } else if direction_in {
            3
        } else {
            2
        };
        let packet = usb::setup_packet(request_type, request, value, index, length);
        {
            let device = &mut self.devices[device_index];
            device.ep0.push(usb::setup(packet, transfer_type));
            if length != 0 {
                device.ep0.push(usb::data(
                    data_physical,
                    u32::from(length),
                    direction_in,
                    true,
                ));
            }
            device.ep0.push(usb::status(!direction_in, length == 0));
        }
        self.doorbell(slot, 1);
        for _ in 0..20_000_000u32 {
            self.poll();
            if let Some(event) = self.control_event.take() {
                if event.slot == slot && event.endpoint == 1 {
                    if event.code != CC_SUCCESS && event.code != CC_SHORT_PACKET {
                        warn!(
                            target: "xhci",
                            "slot {} control {} failed with code {}",
                            slot,
                            request,
                            event.code
                        );
                        return None;
                    }
                    // The event reports the residual length (requested minus
                    // transferred); no-data transfers have a zero residual.
                    return Some(usize::from(length).saturating_sub(event.length as usize));
                }
            }
            core::hint::spin_loop();
        }
        warn!(target: "xhci", "slot {slot} control {request} timed out");
        None
    }

    fn get_descriptor(
        &mut self,
        device_index: usize,
        descriptor_type: u8,
        length: u16,
    ) -> Option<usize> {
        let value = u16::from(descriptor_type) << 8;
        self.control(
            device_index,
            usb::DIR_IN,
            usb::REQ_GET_DESCRIPTOR,
            value,
            0,
            length,
        )
    }
}

fn put_u32(buffer: &mut DmaBuffer, offset: usize, value: u32) {
    let _ = buffer.write_at(offset, &value.to_le_bytes());
}

fn put_u64(buffer: &mut DmaBuffer, offset: usize, value: u64) {
    let _ = buffer.write_at(offset, &value.to_le_bytes());
}

fn context_offset(context_size: usize, index: usize) -> usize {
    32 + context_size * index
}

/// Write a slot context.
fn write_slot_context(
    context: &mut DmaBuffer,
    offset: usize,
    speed: u32,
    route: Route,
    context_entries: u8,
) {
    let route_string = if route.hub_slot == 0 {
        0
    } else {
        u32::from(route.hub_port) & 0xF
    };
    put_u32(
        context,
        offset,
        route_string | (speed << 20) | (u32::from(context_entries) << 27),
    );
    put_u32(context, offset + 4, u32::from(route.root_port) << 16);
    put_u32(
        context,
        offset + 8,
        u32::from(route.hub_slot) | (u32::from(route.hub_port) << 8),
    );
    put_u32(context, offset + 12, 0);
}

/// Write an endpoint context.
fn write_ep_context(
    context: &mut DmaBuffer,
    offset: usize,
    endpoint_type: u32,
    max_packet: u16,
    interval: u8,
    dequeue: u64,
) {
    put_u32(context, offset, u32::from(interval) << 16);
    put_u32(
        context,
        offset + 4,
        (3 << 1) | (endpoint_type << 3) | (u32::from(max_packet) << 16),
    );
    put_u64(context, offset + 8, dequeue | 1);
    put_u32(context, offset + 16, 8);
}

/// Initialise one controller at PCI scan index `index`.
fn init_device(index: usize) -> bool {
    if READY.load(Ordering::Acquire) {
        return true;
    }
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
        warn!(target: "xhci", "{}: no memory BAR0", device.info.address);
        return false;
    };
    let size = bar.size.max(0x8000);
    let Some(registers) = mmio::ioremap(bar.base, size, CacheType::Uncached) else {
        warn!(target: "xhci", "{}: cannot map BAR0", device.info.address);
        return false;
    };

    let cap_length = u64::from(mmio::read8(registers.base()));
    let operational = cap_length;
    let doorbell = u64::from(mmio::read32(registers.base() + 0x14));
    let runtime = u64::from(mmio::read32(registers.base() + 0x18));
    if operational == 0 || runtime == 0 || doorbell == 0 {
        warn!(target: "xhci", "{}: missing register offsets", device.info.address);
        return false;
    }
    let hcs1 = mmio::read32(registers.base() + 4);
    let max_slots = (hcs1 & 0xFF) as usize;
    let max_ports = ((hcs1 >> 24) & 0xFF) as u8;
    let hcc1 = mmio::read32(registers.base() + 0x10);
    let context_size = if hcc1 & (1 << 2) != 0 { 64 } else { 32 };
    info!(
        target: "xhci",
        "{}: {} slots, {} ports, {} byte contexts",
        device.info.address,
        max_slots,
        max_ports,
        context_size
    );
    if max_slots == 0 || max_ports == 0 {
        return false;
    }

    let Some(dcbaa) = DmaBuffer::alloc((max_slots + 1) * 8) else {
        return false;
    };
    let Some(command) = Ring::new(COMMAND_TRBS) else {
        return false;
    };
    let Some(events) = EventRing::new(EVENT_TRBS) else {
        return false;
    };
    let Some(mut erst) = DmaBuffer::alloc(16) else {
        return false;
    };
    let mut erst_bytes = [0u8; 16];
    erst_bytes[0..8].copy_from_slice(&events.physical().to_le_bytes());
    erst_bytes[8..12].copy_from_slice(&(EVENT_TRBS as u32).to_le_bytes());
    if !erst.write_at(0, &erst_bytes) {
        return false;
    }

    let mut controller = Xhci {
        registers,
        operational,
        runtime,
        doorbell,
        context_size,
        dcbaa,
        command,
        events,
        erst,
        devices: Vec::new(),
        command_event: None,
        control_event: None,
        keyboards: 0,
        mice: 0,
    };

    // Stop, reset, and wait for the controller to become ready.
    controller.write32(operational + OP_USBCMD, 0);
    for _ in 0..20_000_000u32 {
        if controller.read32(operational + OP_USBSTS) & USBSTS_HCH != 0 {
            break;
        }
        core::hint::spin_loop();
    }
    controller.write32(operational + OP_USBCMD, USBCMD_HCRST);
    let mut reset = false;
    for _ in 0..20_000_000u32 {
        let status = controller.read32(operational + OP_USBSTS);
        if status & USBSTS_CNR == 0 {
            reset = true;
            break;
        }
        core::hint::spin_loop();
    }
    if !reset {
        warn!(target: "xhci", "controller reset did not complete");
        return false;
    }

    controller.write32(operational + OP_CONFIG, max_slots as u32);
    controller.write64(operational + OP_DCBAAP, controller.dcbaa.physical());
    controller.write64(operational + OP_CRCR, controller.command.physical() | 1);
    controller.write32(runtime + IR0 + IR_ERSTSZ, 1);
    controller.write64(runtime + IR0 + IR_ERSTBA, controller.erst.physical());
    controller.write64(
        runtime + IR0 + IR_ERDP,
        controller.events.physical() | (1 << 3),
    );
    controller.write32(operational + OP_USBCMD, USBCMD_RS);
    let mut running = false;
    for _ in 0..20_000_000u32 {
        if controller.read32(operational + OP_USBSTS) & USBSTS_HCH == 0 {
            running = true;
            break;
        }
        core::hint::spin_loop();
    }
    if !running {
        warn!(target: "xhci", "controller did not start");
        return false;
    }

    for port in 1..=max_ports {
        controller.enumerate_port(port);
    }
    if controller.devices.is_empty() {
        info!(target: "xhci", "no USB devices on the root ports");
        return false;
    }
    info!(
        target: "xhci",
        "ready: {} device(s), {} keyboard(s), {} mouse/mice",
        controller.devices.len(),
        controller.keyboards,
        controller.mice
    );
    if controller.keyboards != 0 || controller.mice != 0 {
        crate::kprintln!(
            "QTEST: usb ready devices={} keyboards={} mice={}",
            controller.devices.len(),
            controller.keyboards,
            controller.mice
        );
    }
    DEVICE_COUNT.store(controller.devices.len() as u64, Ordering::Relaxed);
    KEYBOARD_COUNT.store(controller.keyboards as u64, Ordering::Relaxed);
    MOUSE_COUNT.store(controller.mice as u64, Ordering::Relaxed);
    *INSTANCE.lock() = Some(controller);
    READY.store(true, Ordering::Release);
    true
}

impl Xhci {
    /// Reset one root port and enumerate the device behind it.
    fn enumerate_port(&mut self, port: u8) -> bool {
        let offset = self.operational + OP_PORTSC + u64::from(port - 1) * PORT_STRIDE;
        let portsc = self.read32(offset);
        let status = usb::decode_portsc(portsc);
        if !status.connected {
            return false;
        }
        if !status.powered {
            self.write32(offset, portsc | PORTSC_PP);
        }
        self.write32(offset, self.read32(offset) | PORTSC_PR);
        let mut reset = false;
        for _ in 0..20_000_000u32 {
            let value = self.read32(offset);
            if value & PORTSC_PRC != 0 || value & PORTSC_PR == 0 {
                reset = true;
                self.write32(offset, value | PORTSC_CHANGE_BITS);
                break;
            }
            core::hint::spin_loop();
        }
        if !reset {
            warn!(target: "xhci", "port {port}: reset timed out");
            return false;
        }
        let value = self.read32(offset);
        let status = usb::decode_portsc(value);
        if !status.enabled {
            warn!(target: "xhci", "port {port}: not enabled after reset");
            return false;
        }
        let speed = status.speed;
        if speed != SPEED_FULL && speed != SPEED_LOW && speed != SPEED_HIGH {
            info!(target: "xhci", "port {port}: unsupported speed code {speed}");
            return false;
        }
        info!(
            target: "xhci",
            "port {}: device at speed code {}",
            port,
            speed
        );
        self.enumerate_device(port, speed, Route::root(port))
    }

    fn enumerate_device(&mut self, port: u8, speed: u32, route: Route) -> bool {
        let Ok(event) = self.command(usb::enable_slot()) else {
            return false;
        };
        let slot = event.slot;
        if slot == 0 {
            warn!(target: "xhci", "port {port}: controller returned slot 0");
            return false;
        }

        if self.devices.len() >= MAX_DEVICES {
            return false;
        }
        let Some(ep0) = Ring::new(ENDPOINT_TRBS) else {
            return false;
        };
        let Some(control) = DmaBuffer::alloc(CONTROL_BYTES) else {
            return false;
        };
        let Some(report) = DmaBuffer::alloc(64) else {
            return false;
        };
        let Some(device_context) = DmaBuffer::alloc(4096) else {
            return false;
        };
        let Some(mut input_context) = DmaBuffer::alloc(4096) else {
            return false;
        };
        // DCBAA is indexed by slot id; slot 0 is unused.
        let mut pointer = [0u8; 8];
        pointer.copy_from_slice(&device_context.physical().to_le_bytes());
        if !self.dcbaa.write_at(usize::from(slot) * 8, &pointer) {
            return false;
        }

        let context_size = self.context_size;
        // Address Device: add the slot context and EP0.
        put_u32(&mut input_context, 0, 0); // drop flags
        put_u32(&mut input_context, 4, 0x3); // A0 | A1
        write_slot_context(&mut input_context, 32, speed, route, 1);
        write_ep_context(
            &mut input_context,
            context_offset(context_size, 1),
            4, // control
            64,
            0,
            ep0.physical(),
        );
        if self
            .command(usb::address_device(input_context.physical(), slot))
            .is_err()
        {
            warn!(target: "xhci", "slot {slot}: Address Device failed");
            return false;
        }

        let device = Device {
            slot,
            dci: 0,
            kind: None,
            ep0,
            interrupt_ring: match Ring::new(ENDPOINT_TRBS) {
                Some(ring) => ring,
                None => return false,
            },
            control,
            report,
            _device_context: device_context,
            input_context,
            keyboard: KeyboardState::new(),
        };
        // Keep the ring alive even for a hub; it is simply never configured.
        let device_index = self.devices.len();
        self.devices.push(device);

        let Some(length) = self.get_descriptor(device_index, usb::DESC_DEVICE, 18) else {
            return false;
        };
        if length < 18 {
            warn!(target: "xhci", "slot {slot}: short device descriptor ({length})");
            return false;
        }
        let Some(descriptor) =
            usb::parse_device_descriptor(&self.devices[device_index].control.as_slice()[..18])
        else {
            return false;
        };
        info!(
            target: "xhci",
            "slot {}: device {:04x}:{:04x} class {} max packet {}",
            slot,
            descriptor.vendor,
            descriptor.product,
            descriptor.class,
            descriptor.max_packet0
        );
        if descriptor.class == 9 {
            if route.hub_slot != 0 {
                warn!(target: "xhci", "slot {slot}: nested hub is not supported");
                return false;
            }
            self.enumerate_hub(device_index, port, route);
            return true;
        }

        // Read the configuration header, then the whole configuration.
        let Some(header_length) = self.get_descriptor(device_index, usb::DESC_CONFIGURATION, 9)
        else {
            return false;
        };
        if header_length < 9 {
            return false;
        }
        let Some(total) =
            usb::config_total_length(&self.devices[device_index].control.as_slice()[..9])
        else {
            return false;
        };
        let Some(length) = self.get_descriptor(device_index, usb::DESC_CONFIGURATION, total) else {
            return false;
        };
        let config = &self.devices[device_index].control.as_slice()[..length];
        let Some(interface) = usb::parse_hid_config(config) else {
            info!(target: "xhci", "slot {slot}: no HID boot interface");
            return false;
        };
        info!(
            target: "xhci",
            "slot {}: HID {:?} interface {} endpoint {} max packet {}",
            slot,
            interface.kind,
            interface.interface,
            interface.endpoint,
            interface.max_packet
        );

        // Select configuration 1.
        if self
            .control(device_index, 0x00, usb::REQ_SET_CONFIGURATION, 1, 0, 0)
            .is_none()
        {
            return false;
        }
        // HID class requests: boot protocol and no idle reports.
        self.control(
            device_index,
            0x21,
            usb::REQ_SET_PROTOCOL,
            0,
            u16::from(interface.interface),
            0,
        );
        self.control(
            device_index,
            0x21,
            usb::REQ_SET_IDLE,
            0,
            u16::from(interface.interface),
            0,
        );

        let dci = endpoint_dci(interface.endpoint, true);
        // Configure Endpoint: add the slot context and the interrupt IN EP.
        put_u32(&mut self.devices[device_index].input_context, 0, 0);
        put_u32(
            &mut self.devices[device_index].input_context,
            4,
            1 | (1 << dci),
        );
        write_slot_context(
            &mut self.devices[device_index].input_context,
            32,
            speed,
            route,
            dci,
        );
        let interrupt_ring = self.devices[device_index].interrupt_ring.physical();
        write_ep_context(
            &mut self.devices[device_index].input_context,
            context_offset(self.context_size, usize::from(dci)),
            7, // interrupt IN
            interface.max_packet,
            1,
            interrupt_ring,
        );
        let input_physical = self.devices[device_index].input_context.physical();
        if self
            .command(usb::configure_endpoint(input_physical, slot))
            .is_err()
        {
            warn!(target: "xhci", "slot {slot}: configure endpoint failed");
            return false;
        }

        self.devices[device_index].dci = dci;
        self.devices[device_index].kind = Some(interface.kind);
        match interface.kind {
            HidKind::Keyboard => self.keyboards += 1,
            HidKind::Mouse => self.mice += 1,
        }
        let report_physical = self.devices[device_index].report.physical();
        self.devices[device_index]
            .interrupt_ring
            .push(usb::normal(report_physical, 8, true));
        self.doorbell(slot, dci);
        true
    }

    /// Configure a hub and enumerate the devices on its powered, connected
    /// ports. Only one level of hub is traversed.
    fn enumerate_hub(&mut self, hub_index: usize, root_port: u8, _route: Route) -> usize {
        let slot = self.devices[hub_index].slot;
        if self
            .control(hub_index, 0x00, usb::REQ_SET_CONFIGURATION, 1, 0, 0)
            .is_none()
        {
            warn!(target: "xhci", "hub slot {slot}: SET_CONFIGURATION failed");
            return 0;
        }
        // Hub class descriptor: bNbrPorts is byte 2.
        if self
            .control(hub_index, 0xA0, usb::REQ_GET_DESCRIPTOR, 0x2900, 0, 9)
            .is_none()
        {
            warn!(target: "xhci", "hub slot {slot}: no hub descriptor");
            return 0;
        }
        let ports = self.devices[hub_index].control.as_slice()[2];
        info!(target: "xhci", "hub slot {slot} on port {root_port}: {ports} port(s)");
        let mut found = 0usize;
        for hub_port in 1..=ports {
            // PORT_POWER (feature 8).
            self.control(hub_index, 0x23, 3, 8, u16::from(hub_port), 0);
            delay_ms(10);
            let Some(_) = self.control(hub_index, 0xA3, 0, 0, u16::from(hub_port), 4) else {
                continue;
            };
            let status = read_status(&self.devices[hub_index].control);
            if status & 1 == 0 {
                continue; // no device
            }
            // PORT_RESET (feature 4), then wait for C_PORT_RESET (bit 20).
            self.control(hub_index, 0x23, 3, 4, u16::from(hub_port), 0);
            let mut reset = false;
            for _ in 0..20 {
                delay_ms(5);
                if self
                    .control(hub_index, 0xA3, 0, 0, u16::from(hub_port), 4)
                    .is_none()
                {
                    break;
                }
                if read_status(&self.devices[hub_index].control) & (1 << 20) != 0 {
                    reset = true;
                    break;
                }
            }
            if !reset {
                warn!(
                    target: "xhci",
                    "hub slot {slot} port {hub_port}: reset did not complete"
                );
                continue;
            }
            // C_PORT_RESET is clear-on-write via CLEAR_FEATURE (feature 20).
            self.control(hub_index, 0x23, 1, 20, u16::from(hub_port), 0);
            let Some(_) = self.control(hub_index, 0xA3, 0, 0, u16::from(hub_port), 4) else {
                continue;
            };
            let status = read_status(&self.devices[hub_index].control);
            let speed = if status & (1 << 9) != 0 {
                SPEED_LOW
            } else if status & (1 << 10) != 0 {
                SPEED_HIGH
            } else {
                SPEED_FULL
            };
            info!(
                target: "xhci",
                "hub slot {} port {}: device, status {:#x}, speed code {}",
                slot,
                hub_port,
                status,
                speed
            );
            let child = Route {
                root_port,
                hub_slot: slot,
                hub_port,
            };
            if self.enumerate_device(root_port, speed, child) {
                found += 1;
            }
        }
        found
    }
}

/// Where a device sits below the root complex.
#[derive(Clone, Copy, Debug)]
struct Route {
    /// Root hub port number (1-based).
    root_port: u8,
    /// Parent hub slot id, or zero for a root-port device.
    hub_slot: u8,
    /// Hub port number, or zero for a root-port device.
    hub_port: u8,
}

impl Route {
    const fn root(port: u8) -> Self {
        Self {
            root_port: port,
            hub_slot: 0,
            hub_port: 0,
        }
    }
}

fn read_status(buffer: &DmaBuffer) -> u32 {
    let bytes = buffer.as_slice();
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Busy-wait for a short hub port power/reset delay.
fn delay_ms(milliseconds: u64) {
    let hz = crate::timer::tsc_hz();
    if hz == 0 {
        for _ in 0..1_000_000u32 {
            core::hint::spin_loop();
        }
        return;
    }
    let until = crate::cpu::rdtsc().saturating_add(hz / 1000 * milliseconds);
    while crate::cpu::rdtsc() < until {
        core::hint::spin_loop();
    }
}

/// Endpoint device context index: `2 * endpoint + (IN ? 1 : 0)`.
const fn endpoint_dci(endpoint: u8, direction_in: bool) -> u8 {
    (endpoint << 1) | if direction_in { 1 } else { 0 }
}

/// The driver object registered with the PCI bus.
pub struct XhciDriver;

static DRIVER: XhciDriver = XhciDriver;

impl Driver for XhciDriver {
    fn name(&self) -> &'static str {
        "xhci"
    }

    fn device_match(&self) -> DeviceMatch {
        // Serial bus / USB / xHCI programming interface.
        DeviceMatch {
            vendor: None,
            device: None,
            class: Some(0x0C),
            subclass: Some(0x03),
            prog_if: Some(0x30),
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

/// Drain the event ring from the timer tick.
pub fn on_tick() {
    if !READY.load(Ordering::Acquire) {
        return;
    }
    let mut guard = INSTANCE.lock();
    if let Some(controller) = guard.as_mut() {
        controller.poll();
    }
}

/// Number of HID key transitions decoded from USB.
#[allow(dead_code)] // consumed by the qtest gate and future hwinfo
pub fn keyboard_events() -> u64 {
    KEYBOARD_EVENTS.load(Ordering::Relaxed)
}

/// Number of non-zero mouse movements decoded from USB.
#[allow(dead_code)] // consumed by the qtest gate and future diagnostics
pub fn mouse_moved() -> u64 {
    MOUSE_MOVED.load(Ordering::Relaxed)
}

/// Number of HID mouse reports decoded from USB.
#[allow(dead_code)] // consumed by the qtest gate and future hwinfo
pub fn mouse_events() -> u64 {
    MOUSE_EVENTS.load(Ordering::Relaxed)
}

/// Whether at least one HID device is bound.
#[allow(dead_code)] // used by the qtest build and diagnostics
pub fn ready() -> bool {
    READY.load(Ordering::Acquire)
}

/// Enumerated USB device count.
pub fn device_count() -> u64 {
    DEVICE_COUNT.load(Ordering::Relaxed)
}

/// Enumerated HID keyboard count.
pub fn keyboards() -> u64 {
    KEYBOARD_COUNT.load(Ordering::Relaxed)
}

/// Enumerated HID mouse count.
pub fn mice() -> u64 {
    MOUSE_COUNT.load(Ordering::Relaxed)
}
