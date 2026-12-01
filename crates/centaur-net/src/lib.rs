//! Networking protocols for CentaurOS, independent of the device layer.
//!
//! The kernel owns DMA, virtqueues, and interrupts. This crate owns the parts
//! that are easy to get subtly wrong and cheap to test on the host: packet
//! buffers with headroom, Ethernet framing, ARP, IPv4, ICMP, UDP, DHCP, DNS,
//! and TCP. Everything is `no_std`, allocation is used only for the buffers
//! that are explicitly documented as growing, and no module contains `unsafe`.
//!
//! # Layering
//!
//! ```text
//! application  ping / fetch / ncat / chttpd
//!      │
//!      ▼
//!   TCP / UDP / DHCP / DNS / ICMP          (this crate, sans-I/O)
//!      │
//!      ▼
//!      IPv4 + routing table
//!      │
//!      ▼
//!   ARP cache ── Ethernet ── NetDevice      (driver in the kernel)
//! ```
//!
//! A sans-I/O protocol object never touches a clock, a socket, or a device.
//! Callers pass the current time in microseconds, feed received bytes in, and
//! receive *actions* (send this packet, deliver these bytes, wake this waiter)
//! back. That shape is what makes the deterministic TCP link simulation in
//! `tcp::sim` possible: the same code that runs in the kernel runs against a
//! seeded lossy link on the host.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;

pub mod arp;
pub mod buf;
pub mod dhcp;
pub mod dns;
pub mod ethernet;
pub mod icmp;
pub mod ipv4;
pub mod policy;
pub mod rng;
pub mod tcp;
pub mod udp;
pub mod wire;

/// A 48-bit Ethernet MAC address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MacAddr(pub [u8; 6]);

impl MacAddr {
    /// The all-zero address.
    pub const ZERO: Self = Self([0; 6]);
    /// The broadcast address.
    pub const BROADCAST: Self = Self([0xFF; 6]);

    /// Build a MAC address from six bytes.
    pub const fn new(bytes: [u8; 6]) -> Self {
        Self(bytes)
    }

    /// The raw bytes.
    pub const fn bytes(self) -> [u8; 6] {
        self.0
    }

    /// Whether this is a group (multicast/broadcast) address.
    pub const fn is_group(self) -> bool {
        self.0[0] & 1 != 0
    }

    /// Whether this is the all-zero (unspecified) address.
    pub const fn is_zero(self) -> bool {
        self.0[0] == 0
            && self.0[1] == 0
            && self.0[2] == 0
            && self.0[3] == 0
            && self.0[4] == 0
            && self.0[5] == 0
    }

    /// Whether this is the broadcast address.
    pub const fn is_broadcast(self) -> bool {
        self.0[0] == 0xFF
            && self.0[1] == 0xFF
            && self.0[2] == 0xFF
            && self.0[3] == 0xFF
            && self.0[4] == 0xFF
            && self.0[5] == 0xFF
    }

    /// Parse the conventional `aa:bb:cc:dd:ee:ff` form.
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != 17 {
            return None;
        }
        let mut address = [0u8; 6];
        for (index, slot) in address.iter_mut().enumerate() {
            let offset = index * 3;
            if index != 5 && bytes[offset + 2] != b':' {
                return None;
            }
            let high = hex_digit(bytes[offset])?;
            let low = hex_digit(bytes[offset + 1])?;
            *slot = high << 4 | low;
        }
        Some(Self(address))
    }
}

impl core::fmt::Display for MacAddr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
        )
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// A 32-bit IPv4 address in network byte order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ipv4Addr(pub [u8; 4]);

impl Ipv4Addr {
    /// The unspecified address.
    pub const UNSPECIFIED: Self = Self([0; 4]);
    /// The limited broadcast address.
    pub const BROADCAST: Self = Self([255; 4]);
    /// The QEMU user-net gateway (also the usual first host).
    pub const QEMU_GATEWAY: Self = Self([10, 0, 2, 2]);
    /// The QEMU user-net DNS server.
    pub const QEMU_DNS: Self = Self([10, 0, 2, 3]);

    /// Build an address from four bytes.
    pub const fn new(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }

    /// The raw bytes.
    pub const fn bytes(self) -> [u8; 4] {
        self.0
    }

    /// Parse dotted decimal.
    pub fn parse(text: &str) -> Option<Self> {
        let mut address = [0u8; 4];
        let mut octets = text.split('.');
        for slot in &mut address {
            let octet = octets.next()?;
            if octet.is_empty() || octet.len() > 3 {
                return None;
            }
            let mut value = 0u16;
            for byte in octet.bytes() {
                if !byte.is_ascii_digit() {
                    return None;
                }
                value = value * 10 + u16::from(byte - b'0');
            }
            if value > 255 {
                return None;
            }
            *slot = value as u8;
        }
        if octets.next().is_some() {
            return None;
        }
        Some(Self(address))
    }

    /// Whether the address is unspecified.
    pub const fn is_unspecified(self) -> bool {
        self.0[0] == 0 && self.0[1] == 0 && self.0[2] == 0 && self.0[3] == 0
    }

    /// Whether the address is the limited broadcast address.
    pub const fn is_broadcast(self) -> bool {
        self.0[0] == 255 && self.0[1] == 255 && self.0[2] == 255 && self.0[3] == 255
    }

    /// Whether the address is a multicast address (`224.0.0.0/4`).
    pub const fn is_multicast(self) -> bool {
        self.0[0] & 0xF0 == 224
    }

    /// Whether the address lies in the same subnet as `other`.
    pub const fn same_subnet(self, other: Self, prefix: u8) -> bool {
        let mask = if prefix == 0 {
            0
        } else if prefix >= 32 {
            u32::MAX
        } else {
            u32::MAX << (32 - prefix)
        };
        (self.to_u32() ^ other.to_u32()) & mask == 0
    }

    /// The address as a big-endian integer.
    pub const fn to_u32(self) -> u32 {
        u32::from_be_bytes(self.0)
    }

    /// Build an address from a big-endian integer.
    pub const fn from_u32(value: u32) -> Self {
        Self(value.to_be_bytes())
    }
}

impl core::fmt::Display for Ipv4Addr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}.{}.{}", self.0[0], self.0[1], self.0[2], self.0[3])
    }
}

/// Why a packet could not be parsed or built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetError {
    /// The buffer is shorter than the fixed header.
    Truncated,
    /// A field carries an unsupported or impossible value.
    Malformed,
    /// The checksum does not cover the packet.
    Checksum,
    /// The datagram is a fragment; reassembly is not implemented.
    Fragmented,
    /// The packet belongs to another protocol or address.
    NotForUs,
    /// There is no room in the output buffer.
    NoSpace,
    /// An address could not be resolved (yet).
    Unresolved,
    /// The device rejected or could not accept the frame.
    Device,
    /// The operation is not valid in the current state.
    InvalidState,
    /// The peer reset the connection.
    Reset,
    /// The operation timed out.
    Timeout,
}

impl core::fmt::Display for NetError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let text = match self {
            NetError::Truncated => "truncated packet",
            NetError::Malformed => "malformed packet",
            NetError::Checksum => "checksum mismatch",
            NetError::Fragmented => "fragmented datagram",
            NetError::NotForUs => "packet not addressed to us",
            NetError::NoSpace => "no space in buffer",
            NetError::Unresolved => "address unresolved",
            NetError::Device => "device error",
            NetError::InvalidState => "invalid state for this operation",
            NetError::Reset => "connection reset",
            NetError::Timeout => "timed out",
        };
        f.write_str(text)
    }
}

/// A device that can transmit and receive Ethernet frames.
///
/// Receive is not a method here: drivers queue frames and the stack polls them.
/// That keeps the interrupt handler free of protocol work and lets the host
/// simulation use the same stack code without a device at all.
pub trait NetDevice: Send + Sync {
    /// The device's unicast MAC address.
    fn mac(&self) -> MacAddr;
    /// The largest frame payload (excluding the Ethernet header).
    fn mtu(&self) -> usize;
    /// Queue one Ethernet frame for transmission.
    fn transmit(&self, frame: &[u8]) -> Result<(), NetError>;
}
