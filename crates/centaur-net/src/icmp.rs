//! ICMP echo request and reply.
//!
//! Only the echo pair is implemented. Other types are parsed for their type and
//! code so the stack can log them, but they are never generated.

use crate::{Ipv4Addr, NetError};

/// ICMP type: echo reply.
pub const ECHO_REPLY: u8 = 0;
/// ICMP type: destination unreachable.
pub const DESTINATION_UNREACHABLE: u8 = 3;
/// ICMP type: echo request.
pub const ECHO_REQUEST: u8 = 8;
/// ICMP type: time exceeded.
pub const TIME_EXCEEDED: u8 = 11;
/// Length of the ICMP echo header.
pub const HEADER_LEN: usize = 8;

/// A parsed ICMP message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message<'a> {
    /// ICMP type.
    pub kind: u8,
    /// ICMP code.
    pub code: u8,
    /// Rest-of-header field (identifier for echo messages).
    pub rest: u32,
    /// Message body after the 8-byte header.
    pub payload: &'a [u8],
}

impl Message<'_> {
    /// The echo identifier, when this is an echo message.
    pub fn identifier(&self) -> Option<u16> {
        matches!(self.kind, ECHO_REQUEST | ECHO_REPLY).then_some((self.rest >> 16) as u16)
    }

    /// The echo sequence number, when this is an echo message.
    pub fn sequence(&self) -> Option<u16> {
        matches!(self.kind, ECHO_REQUEST | ECHO_REPLY).then_some(self.rest as u16)
    }
}

/// Parse and checksum an ICMP message.
pub fn parse(bytes: &[u8]) -> Result<Message<'_>, NetError> {
    if bytes.len() < HEADER_LEN {
        return Err(NetError::Truncated);
    }
    if crate::wire::checksum(bytes) != 0 {
        return Err(NetError::Checksum);
    }
    Ok(Message {
        kind: bytes[0],
        code: bytes[1],
        rest: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        payload: &bytes[HEADER_LEN..],
    })
}

/// Build an echo message into `out`, returning its length.
///
/// `identifier` and `sequence` are packed into the rest-of-header field in
/// network order, which is the layout both `ping` and this stack use.
pub fn build_echo(
    out: &mut [u8],
    kind: u8,
    identifier: u16,
    sequence: u16,
    payload: &[u8],
) -> Result<usize, NetError> {
    let total = HEADER_LEN
        .checked_add(payload.len())
        .ok_or(NetError::NoSpace)?;
    if out.len() < total {
        return Err(NetError::NoSpace);
    }
    out[0] = kind;
    out[1] = 0;
    out[2..4].fill(0);
    out[4..6].copy_from_slice(&identifier.to_be_bytes());
    out[6..8].copy_from_slice(&sequence.to_be_bytes());
    out[HEADER_LEN..total].copy_from_slice(payload);
    let checksum = crate::wire::checksum(&out[..total]);
    out[2..4].copy_from_slice(&checksum.to_be_bytes());
    Ok(total)
}

/// Build an echo reply by reflecting `request`.
pub fn build_reply(
    out: &mut [u8],
    identifier: u16,
    sequence: u16,
    payload: &[u8],
) -> Result<usize, NetError> {
    build_echo(out, ECHO_REPLY, identifier, sequence, payload)
}

/// Build an echo request.
pub fn build_request(
    out: &mut [u8],
    identifier: u16,
    sequence: u16,
    payload: &[u8],
) -> Result<usize, NetError> {
    build_echo(out, ECHO_REQUEST, identifier, sequence, payload)
}

/// Whether an ICMP message is addressed to `local` (the kernel never replies
/// to broadcasts).
pub fn is_for_us(destination: Ipv4Addr, local: Ipv4Addr) -> bool {
    destination == local && !destination.is_broadcast() && !destination.is_multicast()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_round_trip() {
        let mut buffer = [0u8; 64];
        let length = build_request(&mut buffer, 0x1234, 7, b"centaur").unwrap();
        let message = parse(&buffer[..length]).unwrap();
        assert_eq!(message.kind, ECHO_REQUEST);
        assert_eq!(message.identifier(), Some(0x1234));
        assert_eq!(message.sequence(), Some(7));
        assert_eq!(message.payload, b"centaur");

        let mut reply = [0u8; 64];
        let length = build_reply(&mut reply, 0x1234, 7, message.payload).unwrap();
        let message = parse(&reply[..length]).unwrap();
        assert_eq!(message.kind, ECHO_REPLY);
        assert_eq!(message.identifier(), Some(0x1234));
    }

    #[test]
    fn bad_checksum_and_short_messages_are_rejected() {
        let mut buffer = [0u8; 16];
        let length = build_request(&mut buffer, 1, 1, b"12345678").unwrap();
        assert_eq!(parse(&buffer[..7]), Err(NetError::Truncated));
        buffer[length - 1] ^= 0xFF;
        assert_eq!(parse(&buffer[..length]), Err(NetError::Checksum));
    }

    #[test]
    fn broadcasts_are_not_for_us() {
        let local = Ipv4Addr::new([10, 0, 2, 15]);
        assert!(is_for_us(local, local));
        assert!(!is_for_us(Ipv4Addr::BROADCAST, local));
        assert!(!is_for_us(Ipv4Addr::new([10, 0, 2, 2]), local));
    }

    proptest::proptest! {
        #[test]
        fn parse_never_panics(bytes in proptest::collection::vec(0u8..=255, 0..128)) {
            let _ = parse(&bytes);
        }
    }
}
