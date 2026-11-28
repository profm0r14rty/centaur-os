//! Ethernet II framing.
//!
//! Only type-length values at or above `0x0600` are accepted as EtherTypes;
//! anything smaller is an 802.3 length field, which CentaurOS does not speak.

use crate::{MacAddr, NetError};

/// Length of an Ethernet II header.
pub const HEADER_LEN: usize = 14;
/// Minimum frame size on the wire, excluding the frame check sequence.
pub const MIN_FRAME_LEN: usize = 60;
/// Maximum standard frame payload (without VLAN tags).
pub const MAX_FRAME_LEN: usize = 1514;
/// EtherType: IPv4.
pub const ETHERTYPE_IPV4: u16 = 0x0800;
/// EtherType: ARP.
pub const ETHERTYPE_ARP: u16 = 0x0806;
/// EtherType: IPv6 (recognised, not implemented).
pub const ETHERTYPE_IPV6: u16 = 0x86DD;
/// EtherType: VLAN-tagged frame.
pub const ETHERTYPE_VLAN: u16 = 0x8100;

/// A parsed Ethernet II frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    /// Destination MAC.
    pub destination: MacAddr,
    /// Source MAC.
    pub source: MacAddr,
    /// Protocol of the payload.
    pub ethertype: u16,
    /// Payload bytes (not including the FCS; it is not present in the buffer).
    pub payload: &'a [u8],
}

/// Parse an Ethernet II frame.
pub fn parse(bytes: &[u8]) -> Result<Frame<'_>, NetError> {
    if bytes.len() < HEADER_LEN {
        return Err(NetError::Truncated);
    }
    let mut destination = [0u8; 6];
    destination.copy_from_slice(&bytes[0..6]);
    let mut source = [0u8; 6];
    source.copy_from_slice(&bytes[6..12]);
    let ethertype = u16::from_be_bytes([bytes[12], bytes[13]]);
    if ethertype < 0x0600 {
        return Err(NetError::Malformed);
    }
    Ok(Frame {
        destination: MacAddr(destination),
        source: MacAddr(source),
        ethertype,
        payload: &bytes[HEADER_LEN..],
    })
}

/// Write a header into the first [`HEADER_LEN`] bytes of `out`.
pub fn write_header(
    out: &mut [u8],
    destination: MacAddr,
    source: MacAddr,
    ethertype: u16,
) -> Result<(), NetError> {
    if out.len() < HEADER_LEN {
        return Err(NetError::NoSpace);
    }
    out[0..6].copy_from_slice(&destination.0);
    out[6..12].copy_from_slice(&source.0);
    out[12..14].copy_from_slice(&ethertype.to_be_bytes());
    Ok(())
}

/// Build a complete frame into `out`, returning its length.
///
/// The frame is padded with zeros to [`MIN_FRAME_LEN`]. Padding is harmless to
/// every protocol in this crate because their length fields bound the payload.
pub fn build(
    out: &mut [u8],
    destination: MacAddr,
    source: MacAddr,
    ethertype: u16,
    payload: &[u8],
) -> Result<usize, NetError> {
    let total = HEADER_LEN
        .checked_add(payload.len())
        .ok_or(NetError::NoSpace)?;
    if out.len() < total.max(MIN_FRAME_LEN) {
        return Err(NetError::NoSpace);
    }
    write_header(out, destination, source, ethertype)?;
    out[HEADER_LEN..total].copy_from_slice(payload);
    let padded = total.max(MIN_FRAME_LEN);
    out[total..padded].fill(0);
    Ok(padded)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DST: MacAddr = MacAddr([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
    const SRC: MacAddr = MacAddr([0x52, 0x54, 0x00, 0x65, 0x43, 0x21]);

    #[test]
    fn build_and_parse_round_trip() {
        let mut frame = [0u8; 128];
        let payload = [1u8, 2, 3, 4, 5];
        let len = build(&mut frame, DST, SRC, ETHERTYPE_IPV4, &payload).unwrap();
        assert_eq!(len, MIN_FRAME_LEN);
        let parsed = parse(&frame[..len]).unwrap();
        assert_eq!(parsed.destination, DST);
        assert_eq!(parsed.source, SRC);
        assert_eq!(parsed.ethertype, ETHERTYPE_IPV4);
        assert_eq!(&parsed.payload[..payload.len()], &payload);
        assert!(parsed.payload[payload.len()..]
            .iter()
            .all(|byte| *byte == 0));
    }

    #[test]
    fn short_and_length_framed_inputs_are_rejected() {
        assert_eq!(parse(&[0u8; 13]), Err(NetError::Truncated));
        let mut frame = [0u8; 14];
        frame[12..14].copy_from_slice(&100u16.to_be_bytes());
        assert_eq!(parse(&frame), Err(NetError::Malformed));
    }

    #[test]
    fn output_must_be_large_enough() {
        let mut small = [0u8; 20];
        assert_eq!(
            build(&mut small, DST, SRC, ETHERTYPE_ARP, &[0u8; 8]),
            Err(NetError::NoSpace)
        );
        let mut header_only = [0u8; 13];
        assert_eq!(
            write_header(&mut header_only, DST, SRC, ETHERTYPE_ARP),
            Err(NetError::NoSpace)
        );
    }

    #[test]
    fn long_payload_is_not_padded() {
        let mut frame = [0u8; 2048];
        let payload = [9u8; 100];
        let len = build(&mut frame, DST, SRC, ETHERTYPE_IPV4, &payload).unwrap();
        assert_eq!(len, HEADER_LEN + payload.len());
    }
}
