//! DNS stub resolver: query building, compressed-response parsing, and a small
//! TTL cache.
//!
//! Only A records over UDP are supported. Name compression pointers are walked
//! with a depth bound and a strict offset check, so a malicious response cannot
//! make the parser loop or read outside the packet.

use alloc::vec::Vec;

use crate::{Ipv4Addr, NetError};

/// The DNS server port.
pub const PORT: u16 = 53;
/// DNS header length.
pub const HEADER_LEN: usize = 12;
/// Record type: IPv4 address.
pub const TYPE_A: u16 = 1;
/// Record class: Internet.
pub const CLASS_IN: u16 = 1;
/// Longest encoded name.
pub const MAX_NAME: usize = 255;
/// Maximum compression-pointer jumps per name.
const MAX_POINTERS: usize = 32;

/// Encode a dotted name as DNS labels.
fn encode_name(out: &mut Vec<u8>, name: &str) -> Result<(), NetError> {
    let trimmed = name.strip_suffix('.').unwrap_or(name);
    if trimmed.is_empty() {
        return Err(NetError::Malformed);
    }
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(NetError::Malformed);
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    if out.len() > MAX_NAME {
        return Err(NetError::Malformed);
    }
    Ok(())
}

/// Build an A query for `name`, returning its length.
pub fn build_query(out: &mut [u8], id: u16, name: &str) -> Result<usize, NetError> {
    let mut body = Vec::new();
    encode_name(&mut body, name)?;
    body.extend_from_slice(&TYPE_A.to_be_bytes());
    body.extend_from_slice(&CLASS_IN.to_be_bytes());
    let total = HEADER_LEN
        .checked_add(body.len())
        .ok_or(NetError::NoSpace)?;
    if out.len() < total {
        return Err(NetError::NoSpace);
    }
    out[..2].copy_from_slice(&id.to_be_bytes());
    out[2..4].copy_from_slice(&0x0100u16.to_be_bytes()); // recursion desired
    out[4..6].copy_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    out[6..8].fill(0);
    out[8..10].fill(0);
    out[10..12].fill(0);
    out[HEADER_LEN..total].copy_from_slice(&body);
    Ok(total)
}

/// Walk a possibly-compressed name, returning the offset just past its on-wire
/// representation (not past the pointed-to data).
///
/// The walk follows compression pointers with a hard jump limit, so a cycle or
/// a pointer outside the packet is rejected rather than looping.
fn skip_name(bytes: &[u8], offset: usize) -> Result<usize, NetError> {
    let mut cursor = offset;
    let mut after_name = None;
    let mut jumps = 0;
    let mut length_seen = 0usize;
    loop {
        let Some(&length) = bytes.get(cursor) else {
            return Err(NetError::Truncated);
        };
        match length & 0xC0 {
            0x00 => {
                cursor += 1;
                if length == 0 {
                    return Ok(after_name.unwrap_or(cursor));
                }
                length_seen = length_seen.saturating_add(usize::from(length) + 1);
                if length_seen > MAX_NAME {
                    return Err(NetError::Malformed);
                }
                cursor = cursor
                    .checked_add(usize::from(length))
                    .ok_or(NetError::Malformed)?;
                if cursor > bytes.len() {
                    return Err(NetError::Truncated);
                }
            }
            0xC0 => {
                if cursor + 1 >= bytes.len() {
                    return Err(NetError::Truncated);
                }
                if after_name.is_none() {
                    after_name = Some(cursor + 2);
                }
                jumps += 1;
                if jumps > MAX_POINTERS {
                    return Err(NetError::Malformed);
                }
                let target = usize::from(u16::from_be_bytes([length & 0x3F, bytes[cursor + 1]]));
                if target >= bytes.len() {
                    return Err(NetError::Malformed);
                }
                cursor = target;
            }
            _ => return Err(NetError::Malformed),
        }
    }
}

/// A parsed DNS response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    /// Transaction id.
    pub id: u16,
    /// Response code (zero is success).
    pub rcode: u8,
    /// Whether the server truncated the response.
    pub truncated: bool,
    /// A records with their TTL in seconds.
    pub addresses: Vec<(Ipv4Addr, u32)>,
}

/// Parse a DNS response.
pub fn parse_response(bytes: &[u8]) -> Result<Response, NetError> {
    if bytes.len() < HEADER_LEN {
        return Err(NetError::Truncated);
    }
    let id = u16::from_be_bytes([bytes[0], bytes[1]]);
    let flags = u16::from_be_bytes([bytes[2], bytes[3]]);
    if flags & 0x8000 == 0 {
        return Err(NetError::Malformed);
    }
    let questions = u16::from_be_bytes([bytes[4], bytes[5]]);
    let answers = u16::from_be_bytes([bytes[6], bytes[7]]);
    let rcode = (flags & 0x000F) as u8;
    let truncated = flags & 0x0200 != 0;

    let mut offset = HEADER_LEN;
    for _ in 0..questions {
        offset = skip_name(bytes, offset)?;
        offset = offset.checked_add(4).ok_or(NetError::Malformed)?;
        if offset > bytes.len() {
            return Err(NetError::Truncated);
        }
    }
    let mut addresses = Vec::new();
    for _ in 0..answers {
        offset = skip_name(bytes, offset)?;
        if offset + 10 > bytes.len() {
            return Err(NetError::Truncated);
        }
        let kind = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
        let class = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]);
        let ttl = u32::from_be_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]);
        let length = usize::from(u16::from_be_bytes([bytes[offset + 8], bytes[offset + 9]]));
        offset += 10;
        let end = offset.checked_add(length).ok_or(NetError::Malformed)?;
        if end > bytes.len() {
            return Err(NetError::Truncated);
        }
        if kind == TYPE_A && class == CLASS_IN && length == 4 {
            addresses.push((
                Ipv4Addr([
                    bytes[offset],
                    bytes[offset + 1],
                    bytes[offset + 2],
                    bytes[offset + 3],
                ]),
                ttl,
            ));
        }
        offset = end;
    }
    Ok(Response {
        id,
        rcode,
        truncated,
        addresses,
    })
}

/// A cached answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CacheEntry {
    name: [u8; 64],
    name_len: u8,
    address: Ipv4Addr,
    expires_at_us: u64,
}

/// A bounded DNS cache keyed by lower-case name.
#[derive(Clone, Debug)]
pub struct DnsCache<const N: usize> {
    entries: [Option<CacheEntry>; N],
    next: usize,
}

impl<const N: usize> Default for DnsCache<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> DnsCache<N> {
    /// Create an empty cache.
    pub const fn new() -> Self {
        Self {
            entries: [None; N],
            next: 0,
        }
    }

    fn key(name: &str) -> Option<([u8; 64], u8)> {
        let mut key = [0u8; 64];
        let bytes = name.as_bytes();
        if bytes.is_empty() || bytes.len() > key.len() {
            return None;
        }
        for (slot, byte) in key.iter_mut().zip(bytes) {
            *slot = byte.to_ascii_lowercase();
        }
        Some((key, bytes.len() as u8))
    }

    /// Look up `name`, evicting an expired entry if found.
    pub fn lookup(&mut self, name: &str, now_us: u64) -> Option<Ipv4Addr> {
        let (key, length) = Self::key(name)?;
        for slot in &mut self.entries {
            if let Some(entry) = slot {
                if entry.name_len == length
                    && entry.name[..usize::from(length)] == key[..usize::from(length)]
                {
                    if entry.expires_at_us > now_us {
                        return Some(entry.address);
                    }
                    *slot = None;
                    return None;
                }
            }
        }
        None
    }

    /// Insert an answer with a TTL in seconds.
    pub fn insert(&mut self, name: &str, address: Ipv4Addr, now_us: u64, ttl_secs: u32) {
        let Some((key, length)) = Self::key(name) else {
            return;
        };
        let expires_at_us = now_us.saturating_add(u64::from(ttl_secs).saturating_mul(1_000_000));
        for entry in self.entries.iter_mut().flatten() {
            if entry.name_len == length
                && entry.name[..usize::from(length)] == key[..usize::from(length)]
            {
                entry.address = address;
                entry.expires_at_us = expires_at_us;
                return;
            }
        }
        let index = self
            .entries
            .iter()
            .position(|slot| slot.is_none())
            .unwrap_or_else(|| {
                let index = self.next % N.max(1);
                self.next = self.next.wrapping_add(1);
                index
            });
        self.entries[index] = Some(CacheEntry {
            name: key,
            name_len: length,
            address,
            expires_at_us,
        });
    }

    /// Remove expired entries.
    pub fn expire(&mut self, now_us: u64) -> usize {
        let mut removed = 0;
        for slot in &mut self.entries {
            if slot.is_some_and(|entry| entry.expires_at_us <= now_us) {
                *slot = None;
                removed += 1;
            }
        }
        removed
    }

    /// Number of live entries.
    pub fn len(&self, now_us: u64) -> usize {
        self.entries
            .iter()
            .flatten()
            .filter(|entry| entry.expires_at_us > now_us)
            .count()
    }

    /// Whether no live entries remain.
    pub fn is_empty(&self, now_us: u64) -> bool {
        self.len(now_us) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    // A real response captured from a recursive resolver for example.com:
    // id 0x4242, two A records, TTL 146 s, names compressed to 0xC00C.
    const EXAMPLE_COM: &str = "424281800001000200000000076578616d706c6503636f6d0000010001c00c00010001000000920004ac4293f3c00c000100010000009200046814179a";

    fn decode(hex: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        let raw = hex.as_bytes();
        let mut index = 0;
        while index + 1 < raw.len() {
            let digit = |byte: u8| -> u8 {
                match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    _ => 0,
                }
            };
            bytes.push(digit(raw[index]) << 4 | digit(raw[index + 1]));
            index += 2;
        }
        bytes
    }

    #[test]
    fn query_encoding_is_canonical() {
        let mut buffer = [0u8; 64];
        let length = build_query(&mut buffer, 0x4242, "example.com").unwrap();
        assert_eq!(
            &buffer[..length],
            &[
                0x42, 0x42, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, b'e',
                b'x', b'a', b'm', b'p', b'l', b'e', 0x03, b'c', b'o', b'm', 0x00, 0x00, 0x01, 0x00,
                0x01,
            ]
        );
        assert_eq!(build_query(&mut buffer, 1, ".."), Err(NetError::Malformed));
    }

    #[test]
    fn parses_a_captured_response() {
        let response = parse_response(&decode(EXAMPLE_COM)).unwrap();
        assert_eq!(response.id, 0x4242);
        assert_eq!(response.rcode, 0);
        assert!(!response.truncated);
        assert_eq!(response.addresses.len(), 2);
        assert_eq!(
            response.addresses[0],
            (Ipv4Addr::new([172, 66, 147, 243]), 146)
        );
        assert_eq!(
            response.addresses[1],
            (Ipv4Addr::new([104, 20, 23, 154]), 146)
        );
    }

    #[test]
    fn name_compression_loops_are_rejected() {
        let mut bytes = vec![0u8; HEADER_LEN];
        bytes[2] = 0x80;
        bytes[6..8].copy_from_slice(&1u16.to_be_bytes());
        // One answer whose name points at itself.
        bytes.extend_from_slice(&[0xC0, 0x0C]);
        bytes.extend_from_slice(&[0u8; 10]);
        assert_eq!(parse_response(&bytes), Err(NetError::Malformed));
    }

    #[test]
    fn cache_round_trip_and_expiry() {
        let mut cache: DnsCache<4> = DnsCache::new();
        let address = Ipv4Addr::new([93, 184, 216, 34]);
        assert_eq!(cache.lookup("Example.COM", 0), None);
        cache.insert("Example.COM", address, 1_000, 60);
        assert_eq!(cache.lookup("example.com", 1_001), Some(address));
        assert_eq!(cache.lookup("example.com", 61_000_001), None);
        assert!(cache.is_empty(61_000_001));
    }

    #[test]
    fn malformed_responses_are_rejected() {
        assert_eq!(parse_response(&[]), Err(NetError::Truncated));
        let mut bytes = vec![0u8; HEADER_LEN];
        assert_eq!(parse_response(&bytes), Err(NetError::Malformed));
        bytes[2] = 0x80;
        bytes[4..6].copy_from_slice(&1u16.to_be_bytes());
        assert_eq!(parse_response(&bytes), Err(NetError::Truncated));
    }

    proptest::proptest! {
        #[test]
        fn parse_never_panics(bytes in proptest::collection::vec(0u8..=255, 0..512)) {
            let _ = parse_response(&bytes);
        }
    }
}
