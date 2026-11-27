//! PS/2 mouse three-byte packet decoding.
//!
//! The mouse sends three-byte packets in stream mode. The first byte must have
//! bit 3 set (the sync/always-one bit); if it does not, the decoder resets and
//! waits for the next packet. Movement is a 9-bit two's-complement value, so
//! negative deltas larger than -128 work correctly.

/// One decoded mouse packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEvent {
    /// Horizontal movement (positive is right).
    pub dx: i16,
    /// Vertical movement (positive is up, as reported by the device).
    pub dy: i16,
    /// Button bits: 1 = left, 2 = right, 4 = middle.
    pub buttons: u8,
    /// X overflow.
    pub x_overflow: bool,
    /// Y overflow.
    pub y_overflow: bool,
}

impl MouseEvent {
    /// `true` when the left button is held.
    pub const fn left(&self) -> bool {
        self.buttons & 1 != 0
    }

    /// `true` when the right button is held.
    pub const fn right(&self) -> bool {
        self.buttons & 2 != 0
    }

    /// `true` when the middle button is held.
    pub const fn middle(&self) -> bool {
        self.buttons & 4 != 0
    }
}

/// Incremental three-byte packet decoder.
#[derive(Clone, Copy, Debug, Default)]
pub struct MousePacketDecoder {
    bytes: [u8; 3],
    len: u8,
}

impl MousePacketDecoder {
    /// A decoder waiting for the first byte.
    pub const fn new() -> Self {
        Self {
            bytes: [0; 3],
            len: 0,
        }
    }

    /// Discard any partial packet (for example after a controller reset).
    pub fn reset(&mut self) {
        self.len = 0;
    }

    /// Feed one byte from the auxiliary port.
    pub fn push(&mut self, byte: u8) -> Option<MouseEvent> {
        if self.len == 0 && byte & 0x08 == 0 {
            // Not a packet header: stay synchronised by ignoring the byte.
            return None;
        }
        self.bytes[self.len as usize] = byte;
        self.len += 1;
        if self.len < 3 {
            return None;
        }
        self.len = 0;
        let flags = self.bytes[0];
        let dx = sign_extend_9(self.bytes[1], flags & 0x10 != 0);
        let dy = sign_extend_9(self.bytes[2], flags & 0x20 != 0);
        Some(MouseEvent {
            dx,
            dy,
            buttons: flags & 0x07,
            x_overflow: flags & 0x40 != 0,
            y_overflow: flags & 0x80 != 0,
        })
    }
}

/// Combine a byte with the header's ninth sign bit.
fn sign_extend_9(byte: u8, negative: bool) -> i16 {
    let value = i16::from(byte);
    if negative {
        value - 256
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positive_movement_and_buttons_decode() {
        let mut decoder = MousePacketDecoder::new();
        assert!(decoder.push(0x09).is_none());
        assert!(decoder.push(10).is_none());
        let event = decoder.push(5).expect("packet");
        assert_eq!(event.dx, 10);
        assert_eq!(event.dy, 5);
        assert!(event.left());
        assert!(!event.right());
        assert!(!event.x_overflow);
    }

    #[test]
    fn negative_movement_uses_the_ninth_bit() {
        let mut decoder = MousePacketDecoder::new();
        decoder.push(0x38); // sync plus Y and X sign bits
        decoder.push(0xFF); // -1
        let event = decoder.push(0x80).expect("packet"); // -128
        assert_eq!(event.dx, -1);
        assert_eq!(event.dy, -128);
    }

    #[test]
    fn overflow_bits_are_reported() {
        let mut decoder = MousePacketDecoder::new();
        decoder.push(0xC8);
        decoder.push(0);
        let event = decoder.push(0).expect("packet");
        assert!(event.x_overflow);
        assert!(event.y_overflow);
    }

    #[test]
    fn a_bad_header_resynchronises() {
        let mut decoder = MousePacketDecoder::new();
        assert!(decoder.push(0x00).is_none());
        assert!(decoder.push(0x09).is_none());
        assert!(decoder.push(0).is_none());
        assert!(decoder.push(0).is_some());
    }

    #[test]
    fn reset_discards_a_partial_packet() {
        let mut decoder = MousePacketDecoder::new();
        decoder.push(0x08);
        decoder.push(1);
        decoder.reset();
        assert!(decoder.push(0x08).is_none());
        assert!(decoder.push(2).is_none());
        let event = decoder.push(3).expect("packet");
        assert_eq!(event.dx, 2);
    }
}
