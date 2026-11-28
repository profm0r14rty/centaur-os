//! UDP: datagram parsing/building and a bounded port table.
//!
//! IPv4 makes the UDP checksum optional (a zero field means "not computed").
//! Received zero checksums are accepted; transmitted datagrams always carry a
//! checksum, with the all-ones encoding for a computed zero.

use crate::{Ipv4Addr, NetError};

/// UDP header length.
pub const HEADER_LEN: usize = 8;
/// First ephemeral port.
pub const EPHEMERAL_START: u16 = 49_152;
/// Last port.
pub const EPHEMERAL_END: u16 = 65_535;

/// A validated UDP datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Datagram<'a> {
    /// Source port.
    pub source_port: u16,
    /// Destination port.
    pub destination_port: u16,
    /// Payload after the header.
    pub payload: &'a [u8],
}

/// Parse and validate a UDP datagram.
///
/// The checksum is verified when non-zero, as required by RFC 768 for IPv4.
pub fn parse(
    bytes: &[u8],
    source: Ipv4Addr,
    destination: Ipv4Addr,
) -> Result<Datagram<'_>, NetError> {
    if bytes.len() < HEADER_LEN {
        return Err(NetError::Truncated);
    }
    let length = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    if length < HEADER_LEN || length > bytes.len() {
        return Err(NetError::Malformed);
    }
    let checksum = u16::from_be_bytes([bytes[6], bytes[7]]);
    if checksum != 0 {
        let mut accumulator = crate::wire::Checksum::new();
        accumulator.add_pseudo_header(source, destination, crate::ipv4::PROTO_UDP, length as u16);
        accumulator.add(&bytes[..length]);
        if accumulator.finish() != 0 {
            return Err(NetError::Checksum);
        }
    }
    Ok(Datagram {
        source_port: u16::from_be_bytes([bytes[0], bytes[1]]),
        destination_port: u16::from_be_bytes([bytes[2], bytes[3]]),
        payload: &bytes[HEADER_LEN..length],
    })
}

/// Build a UDP datagram into `out`, returning its length.
pub fn build(
    out: &mut [u8],
    source: Ipv4Addr,
    destination: Ipv4Addr,
    source_port: u16,
    destination_port: u16,
    payload: &[u8],
) -> Result<usize, NetError> {
    let total = HEADER_LEN
        .checked_add(payload.len())
        .ok_or(NetError::NoSpace)?;
    if total > u16::MAX as usize || out.len() < total {
        return Err(NetError::NoSpace);
    }
    out[0..2].copy_from_slice(&source_port.to_be_bytes());
    out[2..4].copy_from_slice(&destination_port.to_be_bytes());
    out[4..6].copy_from_slice(&(total as u16).to_be_bytes());
    out[6..8].fill(0);
    out[HEADER_LEN..total].copy_from_slice(payload);
    let checksum =
        crate::ipv4::transport_checksum(source, destination, crate::ipv4::PROTO_UDP, &out[..total]);
    out[6..8].copy_from_slice(&checksum.to_be_bytes());
    Ok(total)
}

/// One binding in a [`PortTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Binding {
    port: u16,
    socket: u32,
}

/// A bounded UDP port-to-socket table.
///
/// Ports are unique; binding an in-use port fails. The ephemeral allocator is a
/// round-robin scan so a closed port is reused only after the whole range has
/// been offered once.
pub struct PortTable<const N: usize> {
    entries: [Option<Binding>; N],
    next_ephemeral: u16,
}

impl<const N: usize> Default for PortTable<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> PortTable<N> {
    /// Create an empty table.
    pub const fn new() -> Self {
        Self {
            entries: [None; N],
            next_ephemeral: EPHEMERAL_START,
        }
    }

    /// Bind `port` to `socket`.
    pub fn bind(&mut self, port: u16, socket: u32) -> bool {
        if port == 0
            || self
                .entries
                .iter()
                .flatten()
                .any(|entry| entry.port == port)
        {
            return false;
        }
        let Some(slot) = self.entries.iter_mut().find(|slot| slot.is_none()) else {
            return false;
        };
        *slot = Some(Binding { port, socket });
        true
    }

    /// Bind an unused ephemeral port to `socket`.
    pub fn bind_ephemeral(&mut self, socket: u32) -> Option<u16> {
        let start = self.next_ephemeral;
        let mut candidate = start;
        loop {
            if !(1..=1023).contains(&candidate)
                && !self
                    .entries
                    .iter()
                    .flatten()
                    .any(|entry| entry.port == candidate)
            {
                if self.bind(candidate, socket) {
                    self.next_ephemeral = if candidate == EPHEMERAL_END {
                        EPHEMERAL_START
                    } else {
                        candidate + 1
                    };
                    return Some(candidate);
                }
                return None;
            }
            candidate = if candidate == EPHEMERAL_END {
                EPHEMERAL_START
            } else {
                candidate + 1
            };
            if candidate == start {
                return None;
            }
        }
    }

    /// Look up the socket bound to `port`.
    pub fn lookup(&self, port: u16) -> Option<u32> {
        self.entries
            .iter()
            .flatten()
            .find(|entry| entry.port == port)
            .map(|entry| entry.socket)
    }

    /// Remove a binding owned by `socket`.
    pub fn unbind(&mut self, port: u16, socket: u32) -> bool {
        for slot in &mut self.entries {
            if slot.is_some_and(|entry| entry.port == port && entry.socket == socket) {
                *slot = None;
                return true;
            }
        }
        false
    }

    /// Number of bound ports.
    pub fn len(&self) -> usize {
        self.entries.iter().flatten().count()
    }

    /// Whether no ports are bound.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Ipv4Addr = Ipv4Addr::new([10, 0, 2, 15]);
    const B: Ipv4Addr = Ipv4Addr::new([10, 0, 2, 2]);

    #[test]
    fn build_and_parse_round_trip() {
        let mut datagram = [0u8; 128];
        let length = build(&mut datagram, A, B, 68, 67, b"dhcp").unwrap();
        let parsed = parse(&datagram[..length], A, B).unwrap();
        assert_eq!(parsed.source_port, 68);
        assert_eq!(parsed.destination_port, 67);
        assert_eq!(parsed.payload, b"dhcp");
    }

    #[test]
    fn corruption_is_detected() {
        let mut datagram = [0u8; 128];
        let length = build(&mut datagram, A, B, 1, 2, b"payload").unwrap();
        datagram[10] ^= 0x01;
        assert_eq!(parse(&datagram[..length], A, B), Err(NetError::Checksum));
    }

    #[test]
    fn zero_checksum_is_accepted() {
        let mut datagram = [0u8; 64];
        let length = build(&mut datagram, A, B, 1, 2, b"x").unwrap();
        datagram[6..8].fill(0);
        assert!(parse(&datagram[..length], A, B).is_ok());
    }

    #[test]
    fn length_field_bounds_the_payload() {
        let mut datagram = [0u8; 64];
        let length = build(&mut datagram, A, B, 1, 2, b"abcdef").unwrap();
        assert!(parse(&datagram[..length - 1], A, B).is_err());
        datagram[4..6].copy_from_slice(&7u16.to_be_bytes());
        assert_eq!(parse(&datagram[..length], A, B), Err(NetError::Malformed));
    }

    #[test]
    fn port_table_is_unique_and_allocates_ephemeral_ports() {
        let mut table: PortTable<4> = PortTable::new();
        assert!(table.bind(67, 1));
        assert!(!table.bind(67, 2));
        assert!(!table.bind(0, 2));
        assert_eq!(table.lookup(67), Some(1));
        let ephemeral = table.bind_ephemeral(3).unwrap();
        assert!(ephemeral >= EPHEMERAL_START);
        assert_eq!(table.lookup(ephemeral), Some(3));
        assert!(table.unbind(ephemeral, 3));
        assert_eq!(table.lookup(ephemeral), None);
        assert!(!table.unbind(ephemeral, 3));
    }

    proptest::proptest! {
        #[test]
        fn parse_never_panics(bytes in proptest::collection::vec(0u8..=255, 0..128)) {
            let _ = parse(&bytes, A, B);
        }
    }
}
