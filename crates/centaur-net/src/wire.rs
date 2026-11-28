//! Internet one's-complement checksums.
//!
//! IPv4, ICMP, UDP, and TCP all use the same 16-bit one's-complement sum. UDP
//! and TCP additionally include a pseudo-header carrying the source and
//! destination addresses, the protocol, and the transport length.

/// One's-complement sum accumulator.
#[derive(Clone, Copy, Debug, Default)]
pub struct Checksum {
    sum: u32,
}

impl Checksum {
    /// Create an empty accumulator.
    pub const fn new() -> Self {
        Self { sum: 0 }
    }

    /// Add bytes to the sum, treating an odd trailing byte as the high half of
    /// a 16-bit word.
    pub fn add(&mut self, bytes: &[u8]) {
        let (chunks, remainder) = bytes.as_chunks::<2>();
        for chunk in chunks {
            self.sum += u32::from(u16::from_be_bytes(*chunk));
        }
        if let [last] = remainder {
            self.sum += u32::from(u16::from_be_bytes([*last, 0]));
        }
        self.sum = (self.sum & 0xFFFF) + (self.sum >> 16);
    }

    /// Add the IPv4 pseudo-header fields used by UDP and TCP.
    pub fn add_pseudo_header(
        &mut self,
        source: crate::Ipv4Addr,
        destination: crate::Ipv4Addr,
        protocol: u8,
        length: u16,
    ) {
        self.add(&source.0);
        self.add(&destination.0);
        self.add(&[0, protocol]);
        self.add(&length.to_be_bytes());
    }

    /// Finish the sum, folding carries and complementing.
    ///
    /// Returns zero when the accumulated data (including an embedded checksum)
    /// is valid; a packet builder writes the returned value.
    pub fn finish(mut self) -> u16 {
        while self.sum >> 16 != 0 {
            self.sum = (self.sum & 0xFFFF) + (self.sum >> 16);
        }
        !(self.sum as u16)
    }
}

/// The one's-complement checksum of `data`.
pub fn checksum(data: &[u8]) -> u16 {
    let mut accumulator = Checksum::new();
    accumulator.add(data);
    accumulator.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_ipv4_header_checksum() {
        // A real IPv4 header from a QEMU user-net DHCP packet: 20 bytes with a
        // checksum that must fold to zero.
        let header = [
            0x45, 0x00, 0x01, 0x48, 0x00, 0x00, 0x00, 0x00, 0x40, 0x11, 0x61, 0x95, 0x0A, 0x00,
            0x02, 0x02, 0x0A, 0x00, 0x02, 0x0F,
        ];
        assert_eq!(checksum(&header), 0);
    }

    #[test]
    fn odd_length_is_padded() {
        assert_eq!(checksum(&[0x00]), 0xFFFF);
        assert_eq!(checksum(&[0x00, 0x00]), 0xFFFF);
        assert_eq!(checksum(&[0xFF, 0xFF]), 0);
    }

    #[test]
    fn pseudo_header_contributes() {
        let mut plain = Checksum::new();
        plain.add(&[1, 2, 3, 4]);
        let mut with_pseudo = Checksum::new();
        with_pseudo.add(&[1, 2, 3, 4]);
        with_pseudo.add_pseudo_header(
            crate::Ipv4Addr::new([10, 0, 2, 15]),
            crate::Ipv4Addr::new([10, 0, 2, 2]),
            17,
            8,
        );
        assert_ne!(plain.finish(), with_pseudo.finish());
    }
}
