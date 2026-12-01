//! xHCI transfer-request blocks, USB descriptors, and HID boot reports.
//!
//! The kernel owns the controller registers, rings, doorbells, and DMA
//! allocations. This crate owns the parts that are pure data:
//!
//! - 16-byte TRB encoding for commands, control transfers, and normal
//!   transfers, plus decoding of the events the controller writes back;
//! - USB device/config descriptor walking to find a HID boot interface and its
//!   interrupt IN endpoint;
//! - boot-protocol keyboard/mouse report decoding into `centaur-input` events.
//!
//! Two layouts are easy to get wrong and are encoded once here: the Setup Stage
//! TRB carries the transfer type in bits 17:16 and always sets `IDT`, and the
//! boot keyboard report lists modifier bits separately from the six key usage
//! bytes, so modifier transitions must be diffed against the previous report.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

#[cfg(test)]
extern crate std;

use centaur_input::{KeyCode, KeyEvent, KeyState, MouseEvent};

/// Size of one TRB.
pub const TRB_SIZE: usize = 16;

/// Normal transfer TRB.
pub const TRB_NORMAL: u8 = 1;
/// Setup Stage TRB.
pub const TRB_SETUP: u8 = 2;
/// Data Stage TRB.
pub const TRB_DATA: u8 = 3;
/// Status Stage TRB.
pub const TRB_STATUS: u8 = 4;
/// Link TRB.
pub const TRB_LINK: u8 = 6;
/// Enable Slot command TRB.
pub const TRB_ENABLE_SLOT: u8 = 9;
/// Address Device command TRB.
pub const TRB_ADDRESS_DEVICE: u8 = 11;
/// Configure Endpoint command TRB.
pub const TRB_CONFIGURE_ENDPOINT: u8 = 12;
/// No-op command TRB.
pub const TRB_NOOP_COMMAND: u8 = 23;

/// Transfer Event.
pub const EVENT_TRANSFER: u8 = 32;
/// Command Completion Event.
pub const EVENT_COMMAND_COMPLETE: u8 = 33;
/// Port Status Change Event.
pub const EVENT_PORT_STATUS_CHANGE: u8 = 34;

/// Completion code: success.
pub const CC_SUCCESS: u8 = 1;
/// Completion code: short packet.
pub const CC_SHORT_PACKET: u8 = 13;

/// `PORTSC.CCS`: current connect status.
pub const PORTSC_CCS: u32 = 1 << 0;
/// `PORTSC.PED`: port enabled.
pub const PORTSC_PED: u32 = 1 << 1;
/// `PORTSC.PR`: port reset.
pub const PORTSC_PR: u32 = 1 << 4;
/// `PORTSC.PP`: port power.
pub const PORTSC_PP: u32 = 1 << 9;
/// `PORTSC.PRC`: port reset change.
pub const PORTSC_PRC: u32 = 1 << 21;
/// `PORTSC.CSC`: connect status change.
pub const PORTSC_CSC: u32 = 1 << 17;
/// Speed field shift in `PORTSC`.
pub const PORTSC_SPEED_SHIFT: u32 = 10;
/// Speed field mask in `PORTSC`.
pub const PORTSC_SPEED_MASK: u32 = 0xF;
/// Port change bits cleared by writing one.
pub const PORTSC_CHANGE_BITS: u32 =
    PORTSC_CSC | PORTSC_PRC | (1 << 18) | (1 << 19) | (1 << 20) | (1 << 22) | (1 << 23);

/// USB speed code: full speed.
pub const SPEED_FULL: u32 = 1;
/// USB speed code: low speed.
pub const SPEED_LOW: u32 = 2;
/// USB speed code: high speed.
pub const SPEED_HIGH: u32 = 3;

/// Setup packet `bmRequestType` bit: device-to-host.
pub const DIR_IN: u8 = 0x80;
/// Standard request: get descriptor.
pub const REQ_GET_DESCRIPTOR: u8 = 6;
/// Standard request: set configuration.
pub const REQ_SET_CONFIGURATION: u8 = 9;
/// HID class request: set idle.
pub const REQ_SET_IDLE: u8 = 0x0A;
/// HID class request: set protocol.
pub const REQ_SET_PROTOCOL: u8 = 0x0B;
/// Descriptor type: device.
pub const DESC_DEVICE: u8 = 1;
/// Descriptor type: configuration.
pub const DESC_CONFIGURATION: u8 = 2;

/// One 16-byte transfer-request block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trb {
    /// Parameter field (buffer address, setup packet, or input context).
    pub parameter: u64,
    /// Status field (transfer length or completion code).
    pub status: u32,
    /// Control field (type, flags, slot, endpoint).
    pub control: u32,
}

impl Trb {
    /// Add the ring cycle bit.
    pub const fn with_cycle(self, cycle: bool) -> Self {
        Self {
            parameter: self.parameter,
            status: self.status,
            control: if cycle {
                self.control | 1
            } else {
                self.control & !1
            },
        }
    }

    /// Encode the TRB.
    pub fn to_bytes(self) -> [u8; TRB_SIZE] {
        let mut bytes = [0u8; TRB_SIZE];
        bytes[0..8].copy_from_slice(&self.parameter.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.status.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.control.to_le_bytes());
        bytes
    }

    /// Decode a TRB from controller memory.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < TRB_SIZE {
            return None;
        }
        Some(Self {
            parameter: u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]),
            status: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            control: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
        })
    }

    /// TRB type.
    pub const fn kind(&self) -> u8 {
        ((self.control >> 10) & 0x3F) as u8
    }
}

const fn control(kind: u8, flags: u32) -> u32 {
    ((kind as u32) << 10) | flags
}

/// A normal transfer TRB (used for interrupt IN endpoints).
pub const fn normal(data: u64, length: u32, ioc: bool) -> Trb {
    Trb {
        parameter: data,
        status: length,
        control: 0,
    }
    .with_flags(control(TRB_NORMAL, if ioc { 1 << 5 } else { 0 }))
}

impl Trb {
    const fn with_flags(mut self, control: u32) -> Self {
        self.control = control;
        self
    }
}

/// A Setup Stage TRB containing an 8-byte setup packet.
///
/// `transfer_type` is 0 (no data), 2 (OUT data), or 3 (IN data). `IDT` is
/// always set because the packet is carried in the TRB itself.
pub fn setup(packet: [u8; 8], transfer_type: u8) -> Trb {
    let parameter = u64::from_le_bytes(packet);
    Trb {
        parameter,
        status: 8,
        control: control(TRB_SETUP, (1 << 6) | (u32::from(transfer_type & 0x3) << 16)),
    }
}

/// A Data Stage TRB.
///
/// `ioc` should be set on the data stage when it is the last stage that
/// transfers bytes: the completion event then reports the residual length,
/// from which the caller derives the transferred count.
pub const fn data(address: u64, length: u32, direction_in: bool, ioc: bool) -> Trb {
    Trb {
        parameter: address,
        status: length,
        control: control(TRB_DATA, if ioc { 1 << 5 } else { 0 }),
    }
    .with_dir(direction_in)
}

impl Trb {
    const fn with_dir(mut self, direction_in: bool) -> Self {
        if direction_in {
            self.control |= 1 << 16;
        }
        self
    }
}

/// A Status Stage TRB.
///
/// The direction is IN for a control-OUT or no-data transfer and OUT for a
/// control-IN transfer. `ioc` is set for a no-data transfer, where the status
/// stage is the only completion source.
pub const fn status(direction_in: bool, ioc: bool) -> Trb {
    Trb {
        parameter: 0,
        status: 0,
        control: control(TRB_STATUS, if ioc { 1 << 5 } else { 0 }),
    }
    .with_dir(direction_in)
}

/// A Link TRB back to the start of a ring.
pub const fn link(target: u64, toggle_cycle: bool) -> Trb {
    Trb {
        parameter: target,
        status: 0,
        control: control(TRB_LINK, if toggle_cycle { 1 << 1 } else { 0 }),
    }
}

/// Enable Slot command.
pub const fn enable_slot() -> Trb {
    Trb {
        parameter: 0,
        status: 0,
        control: control(TRB_ENABLE_SLOT, 0),
    }
}

/// Address Device command for `slot`.
pub const fn address_device(input_context: u64, slot: u8) -> Trb {
    Trb {
        parameter: input_context,
        status: 0,
        control: control(TRB_ADDRESS_DEVICE, (slot as u32) << 24),
    }
}

/// Configure Endpoint command for `slot`.
pub const fn configure_endpoint(input_context: u64, slot: u8) -> Trb {
    Trb {
        parameter: input_context,
        status: 0,
        control: control(TRB_CONFIGURE_ENDPOINT, (slot as u32) << 24),
    }
}

/// No-op command, useful as a ring barrier.
pub const fn noop_command() -> Trb {
    Trb {
        parameter: 0,
        status: 0,
        control: control(TRB_NOOP_COMMAND, 0),
    }
}

/// Build an 8-byte setup packet.
pub const fn setup_packet(
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
) -> [u8; 8] {
    [
        request_type,
        request,
        value as u8,
        (value >> 8) as u8,
        index as u8,
        (index >> 8) as u8,
        length as u8,
        (length >> 8) as u8,
    ]
}

/// One event decoded from the event ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    /// Event TRB type.
    pub kind: u8,
    /// Completion code.
    pub code: u8,
    /// Slot id.
    pub slot: u8,
    /// Endpoint DCI.
    pub endpoint: u8,
    /// Transfer length (transfer events) or remaining value.
    pub length: u32,
    /// Event-specific parameter (usually the producing TRB address).
    pub parameter: u64,
}

/// Decode one event TRB.
pub fn parse_event(bytes: &[u8]) -> Option<Event> {
    let trb = Trb::from_bytes(bytes)?;
    Some(Event {
        kind: trb.kind(),
        code: ((trb.status >> 24) & 0xFF) as u8,
        slot: ((trb.control >> 24) & 0xFF) as u8,
        endpoint: ((trb.control >> 16) & 0x1F) as u8,
        length: trb.status & 0x00FF_FFFF,
        parameter: trb.parameter,
    })
}

/// Decode `PORTSC`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortStatus {
    /// Current connect status.
    pub connected: bool,
    /// Port enabled.
    pub enabled: bool,
    /// Reset in progress.
    pub resetting: bool,
    /// Port power.
    pub powered: bool,
    /// Speed code (1 full, 2 low, 3 high, 4 super).
    pub speed: u32,
    /// Connect-status change.
    pub connect_changed: bool,
    /// Port-reset change.
    pub reset_changed: bool,
}

/// Decode a `PORTSC` value.
pub const fn decode_portsc(value: u32) -> PortStatus {
    PortStatus {
        connected: value & PORTSC_CCS != 0,
        enabled: value & PORTSC_PED != 0,
        resetting: value & PORTSC_PR != 0,
        powered: value & PORTSC_PP != 0,
        speed: (value >> PORTSC_SPEED_SHIFT) & PORTSC_SPEED_MASK,
        connect_changed: value & PORTSC_CSC != 0,
        reset_changed: value & PORTSC_PRC != 0,
    }
}

/// The fields of a USB device descriptor that the driver uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceDescriptor {
    /// Vendor id.
    pub vendor: u16,
    /// Product id.
    pub product: u16,
    /// Device class.
    pub class: u8,
    /// `bMaxPacketSize0`.
    pub max_packet0: u8,
}

/// Parse an 18-byte device descriptor.
pub fn parse_device_descriptor(bytes: &[u8]) -> Option<DeviceDescriptor> {
    if bytes.len() < 18 || bytes[0] < 18 || bytes[1] != DESC_DEVICE {
        return None;
    }
    Some(DeviceDescriptor {
        vendor: u16::from_le_bytes([bytes[8], bytes[9]]),
        product: u16::from_le_bytes([bytes[10], bytes[11]]),
        class: bytes[4],
        max_packet0: bytes[7],
    })
}

/// Read `wTotalLength` from a configuration descriptor.
pub fn config_total_length(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 4 || bytes[1] != DESC_CONFIGURATION {
        return None;
    }
    Some(u16::from_le_bytes([bytes[2], bytes[3]]))
}

/// Which boot protocol a HID interface speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HidKind {
    /// Boot keyboard (protocol 1).
    Keyboard,
    /// Boot mouse (protocol 2).
    Mouse,
}

/// A HID boot interface and its interrupt IN endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HidInterface {
    /// `bInterfaceNumber`.
    pub interface: u8,
    /// Boot protocol.
    pub kind: HidKind,
    /// Endpoint number (1..15).
    pub endpoint: u8,
    /// Maximum packet size.
    pub max_packet: u16,
    /// Polling interval.
    pub interval: u8,
}

/// Walk a configuration descriptor and return the first HID boot interface with
/// an interrupt IN endpoint.
pub fn parse_hid_config(bytes: &[u8]) -> Option<HidInterface> {
    let mut offset = 0;
    let mut current: Option<(u8, HidKind)> = None;
    while offset + 2 <= bytes.len() {
        let length = usize::from(bytes[offset]);
        let kind = bytes[offset + 1];
        if length < 2 || offset.checked_add(length)? > bytes.len() {
            return None;
        }
        let descriptor = &bytes[offset..offset + length];
        match kind {
            4 if length >= 9 => {
                let class = descriptor[5];
                let subclass = descriptor[6];
                let protocol = descriptor[7];
                current = if class == 3 && subclass == 1 {
                    match protocol {
                        1 => Some((descriptor[2], HidKind::Keyboard)),
                        2 => Some((descriptor[2], HidKind::Mouse)),
                        _ => None,
                    }
                } else {
                    None
                };
            }
            5 if length >= 7 => {
                if let Some((interface, hid_kind)) = current {
                    let address = descriptor[2];
                    let attributes = descriptor[3];
                    if address & 0x80 != 0 && attributes & 0x3 == 3 {
                        let max_packet = u16::from_le_bytes([descriptor[4], descriptor[5]]) & 0x7FF;
                        return Some(HidInterface {
                            interface,
                            kind: hid_kind,
                            endpoint: address & 0x0F,
                            max_packet,
                            interval: descriptor[6],
                        });
                    }
                }
            }
            _ => {}
        }
        offset += length;
    }
    None
}

/// Decode a boot-protocol mouse report into one event.
pub fn decode_mouse(report: &[u8]) -> Option<MouseEvent> {
    if report.len() < 3 {
        return None;
    }
    Some(MouseEvent {
        dx: i16::from(report[1] as i8),
        dy: i16::from(report[2] as i8),
        buttons: report[0] & 0x7,
        x_overflow: report[0] & 0x40 != 0,
        y_overflow: report[0] & 0x80 != 0,
    })
}

/// Track the previous boot-keyboard report and emit transitions.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyboardState {
    modifiers: u8,
    keys: [u8; 6],
}

impl KeyboardState {
    /// A state with no keys held.
    pub const fn new() -> Self {
        Self {
            modifiers: 0,
            keys: [0; 6],
        }
    }

    /// Decode an 8-byte boot report, calling `emit` for every transition.
    ///
    /// Returns the number of events emitted. Modifier changes are emitted
    /// before key changes so Shift is already down when `c` arrives.
    pub fn decode(&mut self, report: &[u8], mut emit: impl FnMut(KeyEvent)) -> usize {
        if report.len() < 8 {
            return 0;
        }
        let mut count = 0;
        let modifiers = report[0];
        for bit in 0..8u8 {
            let was = self.modifiers & (1 << bit) != 0;
            let now = modifiers & (1 << bit) != 0;
            if was == now {
                continue;
            }
            if let Some(code) = modifier_key(bit) {
                emit(KeyEvent {
                    code,
                    state: if now {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    },
                    extended: false,
                });
                count += 1;
            }
        }
        self.modifiers = modifiers;

        let mut next = [0u8; 6];
        let mut used = 0;
        for &usage in &report[2..8] {
            if usage == 0 || usage == 1 || usage >= 0xE0 {
                continue; // error rolls and modifier usages are not key slots
            }
            next[used] = usage;
            used += 1;
        }

        // Releases first, then presses, matching a normal keyboard stream.
        for &old in &self.keys {
            if old != 0 && !next.contains(&old) {
                if let Some(code) = usage_to_key(old) {
                    emit(KeyEvent::released(code));
                    count += 1;
                }
            }
        }
        for &new in &next[..used] {
            if !self.keys.contains(&new) {
                if let Some(code) = usage_to_key(new) {
                    emit(KeyEvent::pressed(code));
                    count += 1;
                }
            }
        }
        self.keys = next;
        count
    }
}

fn modifier_key(bit: u8) -> Option<KeyCode> {
    Some(match bit {
        0 => KeyCode::LeftCtrl,
        1 => KeyCode::LeftShift,
        2 => KeyCode::LeftAlt,
        3 => KeyCode::LeftMeta,
        4 => KeyCode::RightCtrl,
        5 => KeyCode::RightShift,
        6 => KeyCode::RightAlt,
        7 => KeyCode::RightMeta,
        _ => return None,
    })
}

/// Map a HID keyboard usage id to a logical key.
pub fn usage_to_key(usage: u8) -> Option<KeyCode> {
    Some(match usage {
        0x04..=0x1D => {
            // A..Z are contiguous in both enums.
            const LETTERS: [KeyCode; 26] = [
                KeyCode::A,
                KeyCode::B,
                KeyCode::C,
                KeyCode::D,
                KeyCode::E,
                KeyCode::F,
                KeyCode::G,
                KeyCode::H,
                KeyCode::I,
                KeyCode::J,
                KeyCode::K,
                KeyCode::L,
                KeyCode::M,
                KeyCode::N,
                KeyCode::O,
                KeyCode::P,
                KeyCode::Q,
                KeyCode::R,
                KeyCode::S,
                KeyCode::T,
                KeyCode::U,
                KeyCode::V,
                KeyCode::W,
                KeyCode::X,
                KeyCode::Y,
                KeyCode::Z,
            ];
            LETTERS[usize::from(usage - 0x04)]
        }
        0x1E..=0x27 => {
            const DIGITS: [KeyCode; 10] = [
                KeyCode::Digit1,
                KeyCode::Digit2,
                KeyCode::Digit3,
                KeyCode::Digit4,
                KeyCode::Digit5,
                KeyCode::Digit6,
                KeyCode::Digit7,
                KeyCode::Digit8,
                KeyCode::Digit9,
                KeyCode::Digit0,
            ];
            DIGITS[usize::from(usage - 0x1E)]
        }
        0x28 => KeyCode::Enter,
        0x29 => KeyCode::Escape,
        0x2A => KeyCode::Backspace,
        0x2B => KeyCode::Tab,
        0x2C => KeyCode::Space,
        0x2D => KeyCode::Minus,
        0x2E => KeyCode::Equal,
        0x2F => KeyCode::LeftBracket,
        0x30 => KeyCode::RightBracket,
        0x31 => KeyCode::Backslash,
        0x33 => KeyCode::Semicolon,
        0x34 => KeyCode::Apostrophe,
        0x35 => KeyCode::Backtick,
        0x36 => KeyCode::Comma,
        0x37 => KeyCode::Period,
        0x38 => KeyCode::Slash,
        0x39 => KeyCode::CapsLock,
        0x4F => KeyCode::ArrowRight,
        0x50 => KeyCode::ArrowLeft,
        0x51 => KeyCode::ArrowDown,
        0x52 => KeyCode::ArrowUp,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    #[test]
    fn trb_cycles_and_types_round_trip() {
        let trb = normal(0x1_0000, 8, true).with_cycle(true);
        let bytes = trb.to_bytes();
        let decoded = Trb::from_bytes(&bytes).expect("full TRB");
        assert_eq!(decoded.kind(), TRB_NORMAL);
        assert_eq!(decoded.parameter, 0x1_0000);
        assert_eq!(decoded.status, 8);
        assert_eq!(decoded.control & 1, 1);
        assert_eq!(decoded.control & (1 << 5), 1 << 5);
        assert_eq!(Trb::from_bytes(&bytes[..15]), None);
    }

    #[test]
    fn setup_trb_carries_the_packet_and_transfer_type() {
        let packet = setup_packet(DIR_IN, REQ_GET_DESCRIPTOR, 0x0200, 0, 18);
        let trb = setup(packet, 3).with_cycle(true);
        assert_eq!(trb.kind(), TRB_SETUP);
        assert_eq!(trb.status, 8);
        assert_ne!(trb.control & (1 << 6), 0); // IDT
        assert_eq!((trb.control >> 16) & 0x3, 3); // IN data
        assert_eq!(trb.parameter.to_le_bytes(), packet);
    }

    #[test]
    fn data_and_status_directions() {
        let read = data(0x2000, 64, true, true);
        assert_eq!(read.kind(), TRB_DATA);
        assert_ne!(read.control & (1 << 16), 0);
        assert_eq!(read.status, 64);
        let write = data(0x2000, 64, false, false);
        assert_eq!(write.control & (1 << 16), 0);

        assert_ne!(read.control & (1 << 5), 0); // IOC on the data stage
        let status_in = status(true, true);
        assert_eq!(status_in.kind(), TRB_STATUS);
        assert_ne!(status_in.control & (1 << 16), 0);
        assert_ne!(status_in.control & (1 << 5), 0); // IOC
        let status_out = status(false, false);
        assert_eq!(status_out.control & (1 << 16), 0);
        assert_eq!(status_out.control & (1 << 5), 0);
    }

    #[test]
    fn commands_encode_slot_and_context() {
        let enable = enable_slot();
        assert_eq!(enable.kind(), TRB_ENABLE_SLOT);
        let address = address_device(0x3000, 7);
        assert_eq!(address.kind(), TRB_ADDRESS_DEVICE);
        assert_eq!(address.parameter, 0x3000);
        assert_eq!(address.control >> 24, 7);
        let configure = configure_endpoint(0x4000, 3);
        assert_eq!(configure.kind(), TRB_CONFIGURE_ENDPOINT);
        assert_eq!(configure.control >> 24, 3);
        let link_trb = link(0x5000, true);
        assert_eq!(link_trb.kind(), TRB_LINK);
        assert_eq!(link_trb.parameter, 0x5000);
        assert_ne!(link_trb.control & (1 << 1), 0);
        assert_eq!(noop_command().kind(), TRB_NOOP_COMMAND);
    }

    #[test]
    fn events_decode_completion_slot_endpoint_and_length() {
        let mut bytes = [0u8; 16];
        bytes[0..8].copy_from_slice(&0x1234u64.to_le_bytes());
        // code 1, length 0x40
        bytes[8..12].copy_from_slice(&((1u32 << 24) | 0x40).to_le_bytes());
        // type 32, endpoint 3, slot 2
        bytes[12..16].copy_from_slice(&((2u32 << 24) | (3 << 16) | (32 << 10) | 1).to_le_bytes());
        let event = parse_event(&bytes).expect("event");
        assert_eq!(event.kind, EVENT_TRANSFER);
        assert_eq!(event.code, CC_SUCCESS);
        assert_eq!(event.slot, 2);
        assert_eq!(event.endpoint, 3);
        assert_eq!(event.length, 0x40);
        assert_eq!(event.parameter, 0x1234);
        assert_eq!(parse_event(&bytes[..8]), None);
    }

    #[test]
    fn port_status_decodes_speed_and_changes() {
        let portsc = PORTSC_CCS | PORTSC_PED | PORTSC_PP | (3 << 10) | PORTSC_CSC;
        let status = decode_portsc(portsc);
        assert!(status.connected);
        assert!(status.enabled);
        assert!(status.powered);
        assert_eq!(status.speed, SPEED_HIGH);
        assert!(status.connect_changed);
        assert!(!status.reset_changed);
        assert_eq!(PORTSC_CHANGE_BITS & PORTSC_PRC, PORTSC_PRC);
    }

    fn device_descriptor() -> [u8; 18] {
        let mut bytes = [0u8; 18];
        bytes[0] = 18;
        bytes[1] = DESC_DEVICE;
        bytes[4] = 0;
        bytes[7] = 64;
        bytes[8..10].copy_from_slice(&0x0627u16.to_le_bytes());
        bytes[10..12].copy_from_slice(&0x0001u16.to_le_bytes());
        bytes
    }

    #[test]
    fn device_descriptor_is_validated() {
        let descriptor = parse_device_descriptor(&device_descriptor()).expect("valid");
        assert_eq!(descriptor.vendor, 0x0627);
        assert_eq!(descriptor.product, 1);
        assert_eq!(descriptor.max_packet0, 64);
        assert_eq!(parse_device_descriptor(&[0u8; 17]), None);
        let mut atapi = device_descriptor();
        atapi[1] = 7;
        assert_eq!(parse_device_descriptor(&atapi), None);
    }

    fn config_descriptor(kind: u8, protocol: u8, endpoint: u8) -> Vec<u8> {
        let mut bytes = std::vec![0u8; 9 + 9 + 9 + 7];
        // Configuration.
        bytes[0] = 9;
        bytes[1] = DESC_CONFIGURATION;
        let total = bytes.len() as u16;
        bytes[2..4].copy_from_slice(&total.to_le_bytes());
        // Interface.
        let iface = 9;
        bytes[iface] = 9;
        bytes[iface + 1] = 4;
        bytes[iface + 2] = 0;
        bytes[iface + 5] = kind;
        bytes[iface + 6] = 1;
        bytes[iface + 7] = protocol;
        // HID descriptor (skipped).
        let hid = iface + 9;
        bytes[hid] = 9;
        bytes[hid + 1] = 0x21;
        // Endpoint.
        let ep = hid + 9;
        bytes[ep] = 7;
        bytes[ep + 1] = 5;
        bytes[ep + 2] = 0x80 | endpoint;
        bytes[ep + 3] = 3; // interrupt
        bytes[ep + 4..ep + 6].copy_from_slice(&8u16.to_le_bytes());
        bytes[ep + 6] = 10;
        bytes
    }

    #[test]
    fn config_walk_finds_boot_keyboard_and_mouse() {
        let keyboard = parse_hid_config(&config_descriptor(3, 1, 1)).expect("keyboard");
        assert_eq!(keyboard.kind, HidKind::Keyboard);
        assert_eq!(keyboard.endpoint, 1);
        assert_eq!(keyboard.max_packet, 8);
        assert_eq!(keyboard.interval, 10);
        let mouse = parse_hid_config(&config_descriptor(3, 2, 2)).expect("mouse");
        assert_eq!(mouse.kind, HidKind::Mouse);
        assert_eq!(mouse.endpoint, 2);

        let mut wrong = config_descriptor(8, 1, 1);
        wrong[9 + 5] = 8; // mass storage interface
        assert_eq!(parse_hid_config(&wrong), None);
        assert_eq!(config_total_length(&config_descriptor(3, 1, 1)), Some(34));
    }

    #[test]
    fn keyboard_reports_emit_modifier_then_key_transitions() {
        let mut state = KeyboardState::new();
        let mut events = Vec::new();
        // Shift down, C down.
        let mut report = [0u8; 8];
        report[0] = 0x02;
        report[2] = 0x06; // C
        assert_eq!(state.decode(&report, |event| events.push(event)), 2);
        assert_eq!(events[0].code, KeyCode::LeftShift);
        assert_eq!(events[0].state, KeyState::Pressed);
        assert_eq!(events[1].code, KeyCode::C);
        assert_eq!(events[1].state, KeyState::Pressed);

        // Release C, then Shift.
        events.clear();
        report[0] = 0;
        report[2] = 0;
        assert_eq!(state.decode(&report, |event| events.push(event)), 2);
        assert_eq!(events[0].code, KeyCode::LeftShift);
        assert_eq!(events[0].state, KeyState::Released);
        assert_eq!(events[1].code, KeyCode::C);
        assert_eq!(events[1].state, KeyState::Released);
    }

    #[test]
    fn keyboard_release_order_and_rollover_are_handled() {
        let mut state = KeyboardState::new();
        let mut events = Vec::new();
        let mut report = [0u8; 8];
        report[2] = 0x04; // A
        report[3] = 0x05; // B
        state.decode(&report, |event| events.push(event));
        assert_eq!(events.len(), 2);

        events.clear();
        report[2] = 0x05;
        report[3] = 0x04;
        state.decode(&report, |event| events.push(event));
        // Both are still held; no transitions.
        assert!(events.is_empty());

        events.clear();
        report[2] = 1; // rollover error, ignored
        report[3] = 0;
        state.decode(&report, |event| events.push(event));
        assert_eq!(events.len(), 2); // A and B released
    }

    #[test]
    fn usage_mapping_covers_the_test_keys() {
        assert_eq!(usage_to_key(0x04), Some(KeyCode::A));
        assert_eq!(usage_to_key(0x06), Some(KeyCode::C));
        assert_eq!(usage_to_key(0x50), Some(KeyCode::ArrowLeft));
        assert_eq!(usage_to_key(0x28), Some(KeyCode::Enter));
        assert_eq!(usage_to_key(0x03), None);
    }

    #[test]
    fn mouse_reports_are_signed_and_carry_buttons() {
        let event = decode_mouse(&[1, 5, 0xFD]).expect("mouse");
        assert_eq!(event.dx, 5);
        assert_eq!(event.dy, -3);
        assert!(event.left());
        assert!(!event.right());
        assert_eq!(decode_mouse(&[0, 1]), None);
    }
}
