//! IPv4: header parsing, building, checksums, and a minimal routing table.
//!
//! Fragments are deliberately dropped: reassembly is not implemented, and a
//! counter in the kernel stack makes the policy visible. The header parser
//! accepts options (IHL > 5) but the builder emits none.

use crate::wire::Checksum;
use crate::{Ipv4Addr, MacAddr, NetError};

/// Minimum IPv4 header length.
pub const MIN_HEADER_LEN: usize = 20;
/// Protocol number: ICMP.
pub const PROTO_ICMP: u8 = 1;
/// Protocol number: TCP.
pub const PROTO_TCP: u8 = 6;
/// Protocol number: UDP.
pub const PROTO_UDP: u8 = 17;
/// Don't-fragment flag.
pub const FLAG_DF: u16 = 0x4000;
/// More-fragments flag.
pub const FLAG_MF: u16 = 0x2000;
/// Fragment offset mask.
pub const FRAGMENT_OFFSET_MASK: u16 = 0x1FFF;

/// A validated IPv4 header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Differentiated services / ECN byte.
    pub dscp_ecn: u8,
    /// Datagram identifier.
    pub identification: u16,
    /// Flags and fragment offset.
    pub flags_fragment: u16,
    /// Time to live.
    pub ttl: u8,
    /// Upper-layer protocol.
    pub protocol: u8,
    /// Source address.
    pub source: Ipv4Addr,
    /// Destination address.
    pub destination: Ipv4Addr,
    /// Header length in bytes (including options).
    pub header_len: usize,
}

/// An IPv4 datagram with its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    /// Validated header fields.
    pub header: Header,
    /// Upper-layer payload.
    pub payload: &'a [u8],
}

/// Parse and validate an IPv4 datagram.
///
/// Returns [`NetError::Fragmented`] for any datagram with MF set or a non-zero
/// fragment offset, so the caller can count it without mistaking it for a
/// malformed packet.
pub fn parse(bytes: &[u8]) -> Result<Packet<'_>, NetError> {
    if bytes.len() < MIN_HEADER_LEN {
        return Err(NetError::Truncated);
    }
    if bytes[0] >> 4 != 4 {
        return Err(NetError::Malformed);
    }
    let header_len = usize::from(bytes[0] & 0x0F) * 4;
    if header_len < MIN_HEADER_LEN || header_len > bytes.len() {
        return Err(NetError::Malformed);
    }
    let total_length = usize::from(u16::from_be_bytes([bytes[2], bytes[3]]));
    if total_length < header_len || total_length > bytes.len() {
        return Err(NetError::Malformed);
    }
    if crate::wire::checksum(&bytes[..header_len]) != 0 {
        return Err(NetError::Checksum);
    }
    let flags_fragment = u16::from_be_bytes([bytes[6], bytes[7]]);
    if flags_fragment & FLAG_MF != 0 || flags_fragment & FRAGMENT_OFFSET_MASK != 0 {
        return Err(NetError::Fragmented);
    }
    Ok(Packet {
        header: Header {
            dscp_ecn: bytes[1],
            identification: u16::from_be_bytes([bytes[4], bytes[5]]),
            flags_fragment,
            ttl: bytes[8],
            protocol: bytes[9],
            source: Ipv4Addr([bytes[12], bytes[13], bytes[14], bytes[15]]),
            destination: Ipv4Addr([bytes[16], bytes[17], bytes[18], bytes[19]]),
            header_len,
        },
        payload: &bytes[header_len..total_length],
    })
}

/// Build a datagram into `out`, returning its total length.
pub fn build(
    out: &mut [u8],
    source: Ipv4Addr,
    destination: Ipv4Addr,
    protocol: u8,
    ttl: u8,
    identification: u16,
    payload: &[u8],
) -> Result<usize, NetError> {
    let total = MIN_HEADER_LEN
        .checked_add(payload.len())
        .ok_or(NetError::NoSpace)?;
    if total > u16::MAX as usize || out.len() < total {
        return Err(NetError::NoSpace);
    }
    out[0] = 0x45;
    out[1] = 0;
    out[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    out[4..6].copy_from_slice(&identification.to_be_bytes());
    // The builder never fragments, so DF is set and the offset is zero.
    out[6..8].copy_from_slice(&FLAG_DF.to_be_bytes());
    out[8] = ttl;
    out[9] = protocol;
    out[10..12].fill(0);
    out[12..16].copy_from_slice(&source.0);
    out[16..20].copy_from_slice(&destination.0);
    let checksum = crate::wire::checksum(&out[..MIN_HEADER_LEN]);
    out[10..12].copy_from_slice(&checksum.to_be_bytes());
    out[MIN_HEADER_LEN..total].copy_from_slice(payload);
    Ok(total)
}

/// Build a UDP or TCP checksum over the pseudo-header and transport bytes.
pub fn transport_checksum(
    source: Ipv4Addr,
    destination: Ipv4Addr,
    protocol: u8,
    segment: &[u8],
) -> u16 {
    let mut accumulator = Checksum::new();
    accumulator.add_pseudo_header(
        source,
        destination,
        protocol,
        segment.len().min(u16::MAX as usize) as u16,
    );
    accumulator.add(segment);
    let value = accumulator.finish();
    if value == 0 {
        0xFFFF
    } else {
        value
    }
}

/// A one-interface routing table with a default gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteTable {
    /// The interface address.
    pub local_ip: Ipv4Addr,
    /// The interface prefix length.
    pub prefix: u8,
    /// The default gateway.
    pub gateway: Ipv4Addr,
}

impl RouteTable {
    /// Build a routing table for a configured interface.
    pub const fn new(local_ip: Ipv4Addr, prefix: u8, gateway: Ipv4Addr) -> Self {
        Self {
            local_ip,
            prefix,
            gateway,
        }
    }

    /// The next hop for `destination`: the destination itself on-link, the
    /// gateway otherwise, or broadcast for broadcast packets.
    pub fn next_hop(&self, destination: Ipv4Addr) -> Option<Ipv4Addr> {
        if destination.is_broadcast() || destination.is_multicast() {
            Some(destination)
        } else if destination.is_unspecified() {
            None
        } else if destination.same_subnet(self.local_ip, self.prefix) {
            Some(destination)
        } else if self.gateway.is_unspecified() {
            None
        } else {
            Some(self.gateway)
        }
    }

    /// Whether `destination` is the local interface itself.
    pub const fn is_local(&self, destination: Ipv4Addr) -> bool {
        let left = destination.to_u32();
        let right = self.local_ip.to_u32();
        left == right
    }

    /// The Ethernet destination for a next hop.
    pub fn link_destination(&self, destination: Ipv4Addr) -> MacAddr {
        if destination.is_broadcast() || destination.is_multicast() {
            MacAddr::BROADCAST
        } else {
            MacAddr::ZERO
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A real DHCP packet's IPv4 header from QEMU user networking.
    const HEADER: [u8; 20] = [
        0x45, 0x00, 0x01, 0x48, 0x00, 0x00, 0x00, 0x00, 0x40, 0x11, 0x61, 0x95, 0x0A, 0x00, 0x02,
        0x02, 0x0A, 0x00, 0x02, 0x0F,
    ];

    #[test]
    fn parses_a_captured_header() {
        let mut datagram = [0u8; 328];
        datagram[..20].copy_from_slice(&HEADER);
        let packet = parse(&datagram).unwrap();
        assert_eq!(packet.header.protocol, PROTO_UDP);
        assert_eq!(packet.header.ttl, 64);
        assert_eq!(packet.header.source, Ipv4Addr::QEMU_GATEWAY);
        assert_eq!(packet.header.destination, Ipv4Addr::new([10, 0, 2, 15]));
        assert_eq!(packet.payload.len(), 308);
    }

    #[test]
    fn build_and_parse_round_trip() {
        let source = Ipv4Addr::new([10, 0, 2, 15]);
        let destination = Ipv4Addr::new([10, 0, 2, 2]);
        let mut datagram = [0u8; 128];
        let length = build(
            &mut datagram,
            source,
            destination,
            PROTO_ICMP,
            64,
            0x1234,
            b"hello",
        )
        .unwrap();
        let packet = parse(&datagram[..length]).unwrap();
        assert_eq!(packet.header.source, source);
        assert_eq!(packet.header.destination, destination);
        assert_eq!(packet.header.ttl, 64);
        assert_eq!(packet.header.identification, 0x1234);
        assert_eq!(packet.header.flags_fragment & FLAG_DF, FLAG_DF);
        assert_eq!(packet.payload, b"hello");
    }

    #[test]
    fn malformed_and_fragmented_packets_are_rejected() {
        assert_eq!(parse(&[0u8; 19]), Err(NetError::Truncated));
        let mut datagram = [0u8; 32];
        let length = build(
            &mut datagram,
            Ipv4Addr::QEMU_GATEWAY,
            Ipv4Addr::new([10, 0, 2, 15]),
            PROTO_ICMP,
            64,
            1,
            b"payload",
        )
        .unwrap();
        let mut bad = datagram;
        bad[0] = 0x65;
        assert_eq!(parse(&bad[..length]), Err(NetError::Malformed));
        bad[0] = 0x45;
        bad[9] = PROTO_UDP;
        assert_eq!(parse(&bad[..length]), Err(NetError::Checksum));

        // Set MF and recompute the checksum so only the fragment rule rejects.
        let mut fragmented = datagram;
        fragmented[6] = 0x20;
        fragmented[10] = 0;
        fragmented[11] = 0;
        let checksum = crate::wire::checksum(&fragmented[..20]);
        fragmented[10..12].copy_from_slice(&checksum.to_be_bytes());
        assert_eq!(parse(&fragmented[..length]), Err(NetError::Fragmented));
    }

    #[test]
    fn routing_prefers_on_link_and_falls_back_to_the_gateway() {
        let table = RouteTable::new(Ipv4Addr::new([10, 0, 2, 15]), 24, Ipv4Addr::QEMU_GATEWAY);
        assert_eq!(
            table.next_hop(Ipv4Addr::new([10, 0, 2, 3])),
            Some(Ipv4Addr::new([10, 0, 2, 3]))
        );
        assert_eq!(
            table.next_hop(Ipv4Addr::new([93, 184, 216, 34])),
            Some(Ipv4Addr::QEMU_GATEWAY)
        );
        assert_eq!(
            table.next_hop(Ipv4Addr::BROADCAST),
            Some(Ipv4Addr::BROADCAST)
        );
        assert_eq!(table.next_hop(Ipv4Addr::UNSPECIFIED), None);
        assert!(table.is_local(Ipv4Addr::new([10, 0, 2, 15])));
    }

    proptest::proptest! {
        #[test]
        fn parse_never_panics(bytes in proptest::collection::vec(0u8..=255, 0..256)) {
            let _ = parse(&bytes);
        }
    }
}
