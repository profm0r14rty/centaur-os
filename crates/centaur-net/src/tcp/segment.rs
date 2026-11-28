//! TCP segment encoding, decoding, and checksums.

use alloc::vec::Vec;

use crate::tcp::seq::Seq;
use crate::{Ipv4Addr, NetError};

/// Minimum TCP header length.
pub const MIN_HEADER: usize = 20;
/// Maximum TCP header length (with options).
pub const MAX_HEADER: usize = 60;
/// Default MSS when the peer sends no option (RFC 1122).
pub const DEFAULT_MSS: u16 = 536;
/// Largest MSS we will offer.
pub const MAX_MSS: u16 = 65_495;
/// Flag: FIN.
pub const FIN: u8 = 0x01;
/// Flag: SYN.
pub const SYN: u8 = 0x02;
/// Flag: RST.
pub const RST: u8 = 0x04;
/// Flag: PSH.
pub const PSH: u8 = 0x08;
/// Flag: ACK.
pub const ACK: u8 = 0x10;
/// Flag: URG.
pub const URG: u8 = 0x20;
/// Option: end of option list.
const OPT_EOL: u8 = 0;
/// Option: no operation.
const OPT_NOP: u8 = 1;
/// Option: maximum segment size.
const OPT_MSS: u8 = 2;
/// Option: window scale.
const OPT_WINDOW_SCALE: u8 = 3;
/// Option: SACK permitted.
const OPT_SACK_PERMITTED: u8 = 4;
/// Option: timestamps.
const OPT_TIMESTAMP: u8 = 8;

/// Options found in a segment header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Maximum segment size (SYN only).
    pub mss: Option<u16>,
    /// Window-scale shift offered by the peer (SYN only).
    pub wscale: Option<u8>,
    /// The peer permits SACK.
    pub sack_permitted: bool,
    /// The peer uses timestamps.
    pub timestamp: bool,
}

/// A parsed TCP segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment<'a> {
    /// Source port.
    pub src_port: u16,
    /// Destination port.
    pub dst_port: u16,
    /// Sequence number.
    pub seq: Seq,
    /// Acknowledgement number.
    pub ack: Seq,
    /// Flag bits.
    pub flags: u8,
    /// Advertised window.
    pub window: u16,
    /// Parsed options.
    pub options: Options,
    /// Payload bytes (bounded by the data offset, not the frame padding).
    pub payload: &'a [u8],
    /// Header length in bytes.
    pub header_len: u8,
}

impl Segment<'_> {
    /// Whether the ACK flag is set.
    pub const fn has_ack(&self) -> bool {
        self.flags & ACK != 0
    }

    /// Whether the SYN flag is set.
    pub const fn has_syn(&self) -> bool {
        self.flags & SYN != 0
    }

    /// Whether the FIN flag is set.
    pub const fn has_fin(&self) -> bool {
        self.flags & FIN != 0
    }

    /// Whether the RST flag is set.
    pub const fn has_rst(&self) -> bool {
        self.flags & RST != 0
    }
}

/// Header fields for a segment to be encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Source port.
    pub src_port: u16,
    /// Destination port.
    pub dst_port: u16,
    /// Sequence number.
    pub seq: Seq,
    /// Acknowledgement number.
    pub ack: Seq,
    /// Flag bits.
    pub flags: u8,
    /// Advertised window.
    pub window: u16,
    /// Options to emit (MSS is the only one).
    pub options: Options,
}

fn parse_options(bytes: &[u8]) -> Result<Options, NetError> {
    let mut options = Options::default();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            OPT_EOL => break,
            OPT_NOP => index += 1,
            kind => {
                let Some(&length) = bytes.get(index + 1) else {
                    return Err(NetError::Malformed);
                };
                let length = usize::from(length);
                if length < 2 || index + length > bytes.len() {
                    return Err(NetError::Malformed);
                }
                let value = &bytes[index + 2..index + length];
                match (kind, value) {
                    (OPT_MSS, [a, b]) => options.mss = Some(u16::from_be_bytes([*a, *b])),
                    (OPT_WINDOW_SCALE, [shift]) => {
                        if *shift > 14 {
                            return Err(NetError::Malformed);
                        }
                        options.wscale = Some(*shift);
                    }
                    (OPT_SACK_PERMITTED, []) => options.sack_permitted = true,
                    (OPT_TIMESTAMP, _) => options.timestamp = true,
                    _ => {}
                }
                index += length;
            }
        }
    }
    Ok(options)
}

/// Parse and checksum a TCP segment.
pub fn parse<'a>(
    source: Ipv4Addr,
    destination: Ipv4Addr,
    bytes: &'a [u8],
) -> Result<Segment<'a>, NetError> {
    if bytes.len() < MIN_HEADER {
        return Err(NetError::Truncated);
    }
    let header_len = usize::from(bytes[12] >> 4) * 4;
    if !(MIN_HEADER..=MAX_HEADER).contains(&header_len) || header_len > bytes.len() {
        return Err(NetError::Malformed);
    }
    let options = parse_options(&bytes[MIN_HEADER..header_len])?;
    let mut accumulator = crate::wire::Checksum::new();
    accumulator.add_pseudo_header(
        source,
        destination,
        crate::ipv4::PROTO_TCP,
        bytes.len().min(u16::MAX as usize) as u16,
    );
    accumulator.add(bytes);
    if accumulator.finish() != 0 {
        return Err(NetError::Checksum);
    }
    Ok(Segment {
        src_port: u16::from_be_bytes([bytes[0], bytes[1]]),
        dst_port: u16::from_be_bytes([bytes[2], bytes[3]]),
        seq: Seq(u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])),
        ack: Seq(u32::from_be_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11],
        ])),
        flags: bytes[13],
        window: u16::from_be_bytes([bytes[14], bytes[15]]),
        options,
        payload: &bytes[header_len..],
        header_len: header_len as u8,
    })
}

/// Encode a segment into `out`, returning its length.
pub fn encode(
    out: &mut [u8],
    source: Ipv4Addr,
    destination: Ipv4Addr,
    header: &Header,
    payload: &[u8],
) -> Result<usize, NetError> {
    let mut options = Vec::new();
    if let Some(mss) = header.options.mss {
        options.push(OPT_MSS);
        options.push(4);
        options.extend_from_slice(&mss.to_be_bytes());
    }
    while options.len() % 4 != 0 {
        options.push(OPT_EOL);
    }
    let header_len = MIN_HEADER + options.len();
    if header_len > MAX_HEADER {
        return Err(NetError::Malformed);
    }
    let total = header_len
        .checked_add(payload.len())
        .ok_or(NetError::NoSpace)?;
    if total > u16::MAX as usize || out.len() < total {
        return Err(NetError::NoSpace);
    }
    out[..header_len].fill(0);
    out[0..2].copy_from_slice(&header.src_port.to_be_bytes());
    out[2..4].copy_from_slice(&header.dst_port.to_be_bytes());
    out[4..8].copy_from_slice(&header.seq.0.to_be_bytes());
    out[8..12].copy_from_slice(&header.ack.0.to_be_bytes());
    out[12] = ((header_len / 4) as u8) << 4;
    out[13] = header.flags;
    out[14..16].copy_from_slice(&header.window.to_be_bytes());
    out[16..18].fill(0);
    out[18..20].fill(0);
    out[MIN_HEADER..header_len].copy_from_slice(&options);
    out[header_len..total].copy_from_slice(payload);

    let mut accumulator = crate::wire::Checksum::new();
    accumulator.add_pseudo_header(
        source,
        destination,
        crate::ipv4::PROTO_TCP,
        total.min(u16::MAX as usize) as u16,
    );
    accumulator.add(&out[..total]);
    let mut checksum = accumulator.finish();
    if checksum == 0 {
        checksum = 0xFFFF;
    }
    out[16..18].copy_from_slice(&checksum.to_be_bytes());
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: Ipv4Addr = Ipv4Addr::new([10, 0, 2, 15]);
    const DST: Ipv4Addr = Ipv4Addr::new([10, 0, 2, 2]);

    fn header(flags: u8) -> Header {
        Header {
            src_port: 12_345,
            dst_port: 80,
            seq: Seq(1_000),
            ack: Seq(2_000),
            flags,
            window: 32_000,
            options: Options {
                mss: Some(1460),
                ..Options::default()
            },
        }
    }

    #[test]
    fn round_trip_with_mss() {
        let mut bytes = [0u8; 128];
        let length = encode(&mut bytes, SRC, DST, &header(SYN | ACK), b"hello").unwrap();
        let segment = parse(SRC, DST, &bytes[..length]).unwrap();
        assert_eq!(segment.src_port, 12_345);
        assert_eq!(segment.dst_port, 80);
        assert_eq!(segment.seq, Seq(1_000));
        assert_eq!(segment.ack, Seq(2_000));
        assert_eq!(segment.window, 32_000);
        assert_eq!(segment.options.mss, Some(1460));
        assert_eq!(segment.header_len, 24);
        assert_eq!(segment.payload, b"hello");
    }

    #[test]
    fn option_parsing_is_bounded() {
        let mut bytes = [0u8; 64];
        let length = encode(&mut bytes, SRC, DST, &header(SYN), b"").unwrap();
        assert!(parse(SRC, DST, &bytes[..length]).is_ok());
        bytes[20] = 3;
        bytes[21] = 15;
        assert_eq!(parse(SRC, DST, &bytes[..length]), Err(NetError::Malformed));
    }

    #[test]
    fn checksum_and_bounds_are_checked() {
        let mut bytes = [0u8; 64];
        let length = encode(&mut bytes, SRC, DST, &header(ACK), b"data").unwrap();
        bytes[length - 1] ^= 0xFF;
        assert_eq!(parse(SRC, DST, &bytes[..length]), Err(NetError::Checksum));
        assert_eq!(parse(SRC, DST, &bytes[..19]), Err(NetError::Truncated));
        let mut short = [0u8; 64];
        short[12] = 0xF0;
        assert_eq!(parse(SRC, DST, &short[..40]), Err(NetError::Malformed));
    }

    proptest::proptest! {
        #[test]
        fn parse_never_panics(bytes in proptest::collection::vec(0u8..=255, 0..128)) {
            let _ = parse(SRC, DST, &bytes);
        }
    }
}
