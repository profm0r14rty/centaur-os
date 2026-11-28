//! ARP: Ethernet/IPv4 address resolution with a bounded, expiring cache.
//!
//! The cache is a fixed-size array with linear probing on insert. Entries
//! expire by time rather than by eviction policy, which makes resolution
//! deterministic: a stale mapping is never returned, even if the peer changed
//! its MAC while the kernel was busy. A full cache replaces the entry closest
//! to expiry.

use crate::ethernet::{self, ETHERTYPE_ARP};
use crate::{Ipv4Addr, MacAddr, NetError};

/// ARP packet length for Ethernet/IPv4.
pub const PACKET_LEN: usize = 28;
/// Hardware type: Ethernet.
pub const HARDWARE_ETHERNET: u16 = 1;
/// Protocol type: IPv4.
pub const PROTOCOL_IPV4: u16 = 0x0800;
/// Default cache lifetime.
pub const DEFAULT_TTL_US: u64 = 60 * 1_000_000;

/// ARP operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Operation {
    /// "Who has this address?"
    Request = 1,
    /// "I have it; here is my MAC."
    Reply = 2,
}

impl Operation {
    /// Decode an operation code, or `None` when it is not request/reply.
    pub const fn from_u16(value: u16) -> Option<Self> {
        match value {
            1 => Some(Self::Request),
            2 => Some(Self::Reply),
            _ => None,
        }
    }
}

/// A parsed Ethernet/IPv4 ARP packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    /// Operation.
    pub operation: Operation,
    /// Sender hardware address.
    pub sender_mac: MacAddr,
    /// Sender protocol address.
    pub sender_ip: Ipv4Addr,
    /// Target hardware address (zero in a request).
    pub target_mac: MacAddr,
    /// Target protocol address.
    pub target_ip: Ipv4Addr,
}

impl Packet {
    /// Parse an ARP payload (without the Ethernet header).
    pub fn parse(bytes: &[u8]) -> Result<Self, NetError> {
        if bytes.len() < PACKET_LEN {
            return Err(NetError::Truncated);
        }
        let hardware = u16::from_be_bytes([bytes[0], bytes[1]]);
        let protocol = u16::from_be_bytes([bytes[2], bytes[3]]);
        let hardware_len = bytes[4];
        let protocol_len = bytes[5];
        if hardware != HARDWARE_ETHERNET
            || protocol != PROTOCOL_IPV4
            || hardware_len != 6
            || protocol_len != 4
        {
            return Err(NetError::Malformed);
        }
        let operation = Operation::from_u16(u16::from_be_bytes([bytes[6], bytes[7]]))
            .ok_or(NetError::Malformed)?;
        let mut sender_mac = [0u8; 6];
        sender_mac.copy_from_slice(&bytes[8..14]);
        let sender_ip = Ipv4Addr([bytes[14], bytes[15], bytes[16], bytes[17]]);
        let mut target_mac = [0u8; 6];
        target_mac.copy_from_slice(&bytes[18..24]);
        let target_ip = Ipv4Addr([bytes[24], bytes[25], bytes[26], bytes[27]]);
        Ok(Self {
            operation,
            sender_mac: MacAddr(sender_mac),
            sender_ip,
            target_mac: MacAddr(target_mac),
            target_ip,
        })
    }

    /// Serialise the ARP payload into `out`, returning its length.
    pub fn write(&self, out: &mut [u8]) -> Result<usize, NetError> {
        if out.len() < PACKET_LEN {
            return Err(NetError::NoSpace);
        }
        out[0..2].copy_from_slice(&HARDWARE_ETHERNET.to_be_bytes());
        out[2..4].copy_from_slice(&PROTOCOL_IPV4.to_be_bytes());
        out[4] = 6;
        out[5] = 4;
        out[6..8].copy_from_slice(&(self.operation as u16).to_be_bytes());
        out[8..14].copy_from_slice(&self.sender_mac.0);
        out[14..18].copy_from_slice(&self.sender_ip.0);
        out[18..24].copy_from_slice(&self.target_mac.0);
        out[24..28].copy_from_slice(&self.target_ip.0);
        Ok(PACKET_LEN)
    }
}

/// Build a broadcast ARP request into `out`, returning the frame length.
pub fn build_request(
    out: &mut [u8],
    source_mac: MacAddr,
    source_ip: Ipv4Addr,
    target_ip: Ipv4Addr,
) -> Result<usize, NetError> {
    let packet = Packet {
        operation: Operation::Request,
        sender_mac: source_mac,
        sender_ip: source_ip,
        target_mac: MacAddr::ZERO,
        target_ip,
    };
    build_frame(out, MacAddr::BROADCAST, source_mac, &packet)
}

/// Build a unicast ARP reply into `out`, returning the frame length.
pub fn build_reply(
    out: &mut [u8],
    source_mac: MacAddr,
    source_ip: Ipv4Addr,
    target_mac: MacAddr,
    target_ip: Ipv4Addr,
) -> Result<usize, NetError> {
    let packet = Packet {
        operation: Operation::Reply,
        sender_mac: source_mac,
        sender_ip: source_ip,
        target_mac,
        target_ip,
    };
    build_frame(out, target_mac, source_mac, &packet)
}

fn build_frame(
    out: &mut [u8],
    destination: MacAddr,
    source: MacAddr,
    packet: &Packet,
) -> Result<usize, NetError> {
    if out.len() < ethernet::HEADER_LEN + PACKET_LEN {
        return Err(NetError::NoSpace);
    }
    let mut payload = [0u8; PACKET_LEN];
    packet.write(&mut payload)?;
    ethernet::build(out, destination, source, ETHERTYPE_ARP, &payload)
}

/// One cached mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    ip: Ipv4Addr,
    mac: MacAddr,
    expires_at: u64,
}

/// A bounded ARP cache.
///
/// `N` is the number of slots; a full cache evicts the entry with the earliest
/// expiry. Lookups also remove an expired entry, so a timeout is observable
/// immediately rather than only on the next insert.
#[derive(Clone, Debug)]
pub struct ArpCache<const N: usize> {
    entries: [Option<Entry>; N],
    replacements: u64,
}

impl<const N: usize> Default for ArpCache<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> ArpCache<N> {
    /// Create an empty cache.
    pub const fn new() -> Self {
        Self {
            entries: [None; N],
            replacements: 0,
        }
    }

    /// Look up `ip` at time `now_us`, removing it when expired.
    pub fn lookup(&mut self, ip: Ipv4Addr, now_us: u64) -> Option<MacAddr> {
        for slot in &mut self.entries {
            if let Some(entry) = slot {
                if entry.ip == ip {
                    if entry.expires_at > now_us {
                        return Some(entry.mac);
                    }
                    *slot = None;
                    return None;
                }
            }
        }
        None
    }

    /// Insert or refresh a mapping.
    pub fn insert(&mut self, ip: Ipv4Addr, mac: MacAddr, now_us: u64, ttl_us: u64) -> bool {
        let expires_at = now_us.saturating_add(ttl_us);
        // Refresh an existing entry first so a bounded cache does not churn.
        for entry in self.entries.iter_mut().flatten() {
            if entry.ip == ip {
                *entry = Entry {
                    ip,
                    mac,
                    expires_at,
                };
                return false;
            }
        }
        if let Some(slot) = self.entries.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(Entry {
                ip,
                mac,
                expires_at,
            });
            return false;
        }
        // Full: replace the entry closest to expiry.
        let mut victim = 0;
        let mut earliest = u64::MAX;
        for (index, slot) in self.entries.iter().enumerate() {
            if let Some(entry) = slot {
                if entry.expires_at < earliest {
                    earliest = entry.expires_at;
                    victim = index;
                }
            }
        }
        self.entries[victim] = Some(Entry {
            ip,
            mac,
            expires_at,
        });
        self.replacements = self.replacements.saturating_add(1);
        true
    }

    /// Drop every expired entry, returning how many were removed.
    pub fn expire(&mut self, now_us: u64) -> usize {
        let mut removed = 0;
        for slot in &mut self.entries {
            if slot.is_some_and(|entry| entry.expires_at <= now_us) {
                *slot = None;
                removed += 1;
            }
        }
        removed
    }

    /// Remove one mapping.
    pub fn remove(&mut self, ip: Ipv4Addr) -> bool {
        for slot in &mut self.entries {
            if slot.is_some_and(|entry| entry.ip == ip) {
                *slot = None;
                return true;
            }
        }
        false
    }

    /// Number of live entries at `now_us`.
    pub fn len(&self, now_us: u64) -> usize {
        self.entries
            .iter()
            .flatten()
            .filter(|entry| entry.expires_at > now_us)
            .count()
    }

    /// Whether no live entries remain at `now_us`.
    pub fn is_empty(&self, now_us: u64) -> bool {
        self.len(now_us) == 0
    }

    /// How many inserts had to evict a live entry.
    pub const fn replacements(&self) -> u64 {
        self.replacements
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Packet fixtures shaped exactly like QEMU user networking: the guest at
    // 10.0.2.15 asks for the gateway 10.0.2.2.
    const REQUEST: [u8; 42] = [
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x52, 0x54, 0x00, 0x12, 0x34, 0x56, 0x08, 0x06, 0x00,
        0x01, 0x08, 0x00, 0x06, 0x04, 0x00, 0x01, 0x52, 0x54, 0x00, 0x12, 0x34, 0x56, 0x0a, 0x00,
        0x02, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x02, 0x02,
    ];
    // The gateway's reply: 52:55:0a:00:02:02 owns 10.0.2.2.
    const REPLY: [u8; 42] = [
        0x52, 0x54, 0x00, 0x12, 0x34, 0x56, 0x52, 0x55, 0x0a, 0x00, 0x02, 0x02, 0x08, 0x06, 0x00,
        0x01, 0x08, 0x00, 0x06, 0x04, 0x00, 0x02, 0x52, 0x55, 0x0a, 0x00, 0x02, 0x02, 0x0a, 0x00,
        0x02, 0x02, 0x52, 0x54, 0x00, 0x12, 0x34, 0x56, 0x0a, 0x00, 0x02, 0x0f,
    ];

    #[test]
    fn parses_a_captured_request() {
        let frame = ethernet::parse(&REQUEST).unwrap();
        assert_eq!(frame.ethertype, ETHERTYPE_ARP);
        let packet = Packet::parse(frame.payload).unwrap();
        assert_eq!(packet.operation, Operation::Request);
        assert_eq!(packet.sender_ip, Ipv4Addr::new([10, 0, 2, 15]));
        assert_eq!(packet.target_ip, Ipv4Addr::QEMU_GATEWAY);
        assert_eq!(packet.target_mac, MacAddr::ZERO);
    }

    #[test]
    fn parses_a_captured_reply_and_builds_it_back() {
        let frame = ethernet::parse(&REPLY).unwrap();
        let packet = Packet::parse(frame.payload).unwrap();
        assert_eq!(packet.operation, Operation::Reply);
        assert_eq!(
            packet.sender_mac,
            MacAddr([0x52, 0x55, 0x0a, 0x00, 0x02, 0x02])
        );

        let mut out = [0u8; 64];
        let len = build_reply(
            &mut out,
            packet.sender_mac,
            packet.sender_ip,
            packet.target_mac,
            packet.target_ip,
        )
        .unwrap();
        assert_eq!(&out[..REPLY.len()], &REPLY[..]);
        assert!(out[REPLY.len()..len].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn request_is_broadcast_and_padded() {
        let mut out = [0u8; 64];
        let len = build_request(
            &mut out,
            MacAddr([1, 2, 3, 4, 5, 6]),
            Ipv4Addr::new([10, 0, 2, 15]),
            Ipv4Addr::QEMU_GATEWAY,
        )
        .unwrap();
        assert_eq!(len, ethernet::MIN_FRAME_LEN);
        let frame = ethernet::parse(&out[..len]).unwrap();
        assert_eq!(frame.destination, MacAddr::BROADCAST);
        assert_eq!(frame.ethertype, ETHERTYPE_ARP);
    }

    #[test]
    fn malformed_packets_are_rejected() {
        assert_eq!(Packet::parse(&[]), Err(NetError::Truncated));
        let mut bad = [0u8; PACKET_LEN];
        bad[0..2].copy_from_slice(&6u16.to_be_bytes());
        assert_eq!(Packet::parse(&bad), Err(NetError::Malformed));
        let mut unknown = [0u8; PACKET_LEN];
        unknown[0..2].copy_from_slice(&1u16.to_be_bytes());
        unknown[2..4].copy_from_slice(&0x0800u16.to_be_bytes());
        unknown[4] = 6;
        unknown[5] = 4;
        unknown[6..8].copy_from_slice(&9u16.to_be_bytes());
        assert_eq!(Packet::parse(&unknown), Err(NetError::Malformed));
    }

    #[test]
    fn cache_expires_and_replaces() {
        let ip = Ipv4Addr::new([10, 0, 2, 2]);
        let mac = MacAddr([0x52, 0x55, 0x0a, 0x00, 0x02, 0x02]);
        let mut cache: ArpCache<2> = ArpCache::new();
        assert_eq!(cache.lookup(ip, 0), None);
        assert!(!cache.insert(ip, mac, 1_000, 5_000));
        assert_eq!(cache.lookup(ip, 5_999), Some(mac));
        assert_eq!(cache.lookup(ip, 6_000), None);
        assert!(cache.is_empty(6_000));
        assert_eq!(cache.expire(6_000), 0);
    }

    #[test]
    fn full_cache_evicts_the_soonest_to_expire() {
        let mut cache: ArpCache<2> = ArpCache::new();
        let first = Ipv4Addr::new([10, 0, 2, 1]);
        let second = Ipv4Addr::new([10, 0, 2, 2]);
        let third = Ipv4Addr::new([10, 0, 2, 3]);
        let mac = MacAddr([0x52, 0x55, 0x0a, 0x00, 0x02, 0x01]);
        cache.insert(first, mac, 0, 1_000);
        cache.insert(second, mac, 0, 2_000);
        assert!(cache.insert(third, mac, 0, 3_000));
        assert_eq!(cache.lookup(first, 100), None);
        assert_eq!(cache.lookup(second, 100), Some(mac));
        assert_eq!(cache.lookup(third, 100), Some(mac));
        assert_eq!(cache.replacements(), 1);
    }

    proptest::proptest! {
        #[test]
        fn parse_never_panics(bytes in proptest::collection::vec(0u8..=255, 0..96)) {
            let _ = Packet::parse(&bytes);
        }
    }
}
