//! DHCP client: wire format, option parsing, and the RFC 2131 lease state
//! machine (discover, offer, request, ack, renewal, rebinding).
//!
//! The client is sans-I/O: [`Client::poll`] takes the current time and at most
//! one received BOOTP datagram, and returns the packets to send and the lease
//! to install. The kernel owns the UDP socket and the ARP cache.

use alloc::vec;
use alloc::vec::Vec;

use crate::rng::SplitMix64;
use crate::{Ipv4Addr, MacAddr, NetError};

/// DHCP server port.
pub const SERVER_PORT: u16 = 67;
/// DHCP client port.
pub const CLIENT_PORT: u16 = 68;
/// BOOTP fixed header plus magic cookie.
pub const MIN_LEN: usize = 240;
/// The DHCP magic cookie.
pub const MAGIC_COOKIE: u32 = 0x6382_5363;
/// Option: subnet mask.
pub const OPT_SUBNET_MASK: u8 = 1;
/// Option: router.
pub const OPT_ROUTER: u8 = 3;
/// Option: DNS server.
pub const OPT_DNS: u8 = 6;
/// Option: requested IP address.
pub const OPT_REQUESTED_IP: u8 = 50;
/// Option: lease time in seconds.
pub const OPT_LEASE_TIME: u8 = 51;
/// Option: message type.
pub const OPT_MESSAGE_TYPE: u8 = 53;
/// Option: server identifier.
pub const OPT_SERVER_ID: u8 = 54;
/// Option: parameter request list.
pub const OPT_PARAMETER_LIST: u8 = 55;
/// Option: renewal time (T1).
pub const OPT_RENEWAL_TIME: u8 = 58;
/// Option: rebinding time (T2).
pub const OPT_REBINDING_TIME: u8 = 59;
/// Option: client identifier.
pub const OPT_CLIENT_ID: u8 = 61;
/// Option: end of options.
pub const OPT_END: u8 = 255;

/// DHCP message type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MessageType {
    /// Client broadcast looking for a server.
    Discover = 1,
    /// Server's offer.
    Offer = 2,
    /// Client's request for an offer.
    Request = 3,
    /// Client declines an address.
    Decline = 4,
    /// Server's acknowledgement.
    Ack = 5,
    /// Server's refusal.
    Nak = 6,
    /// Client releases its lease.
    Release = 7,
    /// Client asks for configuration only.
    Inform = 8,
}

impl MessageType {
    /// Decode a message-type option value.
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Discover),
            2 => Some(Self::Offer),
            3 => Some(Self::Request),
            4 => Some(Self::Decline),
            5 => Some(Self::Ack),
            6 => Some(Self::Nak),
            7 => Some(Self::Release),
            8 => Some(Self::Inform),
            _ => None,
        }
    }
}

/// A parsed DHCP/BOOTP message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message {
    /// BOOTP operation: 1 request, 2 reply.
    pub op: u8,
    /// Transaction id.
    pub xid: u32,
    /// Seconds since the client started.
    pub secs: u16,
    /// Flags (broadcast bit 0x8000).
    pub flags: u16,
    /// Client address, if bound.
    pub ciaddr: Ipv4Addr,
    /// Address offered to the client.
    pub yiaddr: Ipv4Addr,
    /// Next server address.
    pub siaddr: Ipv4Addr,
    /// Relay agent address.
    pub giaddr: Ipv4Addr,
    /// Client hardware address.
    pub chaddr: MacAddr,
    /// Message type option.
    pub message_type: Option<MessageType>,
    /// Subnet mask option.
    pub subnet_mask: Option<Ipv4Addr>,
    /// Router option.
    pub router: Option<Ipv4Addr>,
    /// DNS server option.
    pub dns: Option<Ipv4Addr>,
    /// Lease time option in seconds.
    pub lease_secs: Option<u32>,
    /// Renewal time option in seconds.
    pub renewal_secs: Option<u32>,
    /// Rebinding time option in seconds.
    pub rebinding_secs: Option<u32>,
    /// Server identifier option.
    pub server_id: Option<Ipv4Addr>,
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Parse a DHCP message, returning individual option errors as absent fields.
pub fn parse(bytes: &[u8]) -> Result<Message, NetError> {
    if bytes.len() < MIN_LEN {
        return Err(NetError::Truncated);
    }
    if read_u32(bytes, 236) != MAGIC_COOKIE {
        return Err(NetError::Malformed);
    }
    let mut message = Message {
        op: bytes[0],
        xid: read_u32(bytes, 4),
        secs: u16::from_be_bytes([bytes[8], bytes[9]]),
        flags: u16::from_be_bytes([bytes[10], bytes[11]]),
        ciaddr: Ipv4Addr([bytes[12], bytes[13], bytes[14], bytes[15]]),
        yiaddr: Ipv4Addr([bytes[16], bytes[17], bytes[18], bytes[19]]),
        siaddr: Ipv4Addr([bytes[20], bytes[21], bytes[22], bytes[23]]),
        giaddr: Ipv4Addr([bytes[24], bytes[25], bytes[26], bytes[27]]),
        chaddr: MacAddr([
            bytes[28], bytes[29], bytes[30], bytes[31], bytes[32], bytes[33],
        ]),
        message_type: None,
        subnet_mask: None,
        router: None,
        dns: None,
        lease_secs: None,
        renewal_secs: None,
        rebinding_secs: None,
        server_id: None,
    };
    let mut offset = MIN_LEN;
    while offset < bytes.len() {
        let code = bytes[offset];
        offset += 1;
        match code {
            0 => continue,
            OPT_END => break,
            _ => {}
        }
        let Some(&length) = bytes.get(offset) else {
            break;
        };
        offset += 1;
        let end = offset.saturating_add(usize::from(length));
        if end > bytes.len() {
            break;
        }
        let value = &bytes[offset..end];
        match (code, value) {
            (OPT_MESSAGE_TYPE, [kind, ..]) => {
                message.message_type = MessageType::from_u8(*kind);
            }
            (OPT_SUBNET_MASK, [a, b, c, d, ..]) => {
                message.subnet_mask = Some(Ipv4Addr([*a, *b, *c, *d]));
            }
            (OPT_ROUTER, [a, b, c, d, ..]) => {
                message.router = Some(Ipv4Addr([*a, *b, *c, *d]));
            }
            (OPT_DNS, [a, b, c, d, ..]) => {
                message.dns = Some(Ipv4Addr([*a, *b, *c, *d]));
            }
            (OPT_SERVER_ID, [a, b, c, d, ..]) => {
                message.server_id = Some(Ipv4Addr([*a, *b, *c, *d]));
            }
            (OPT_LEASE_TIME, [a, b, c, d, ..]) => {
                message.lease_secs = Some(u32::from_be_bytes([*a, *b, *c, *d]));
            }
            (OPT_RENEWAL_TIME, [a, b, c, d, ..]) => {
                message.renewal_secs = Some(u32::from_be_bytes([*a, *b, *c, *d]));
            }
            (OPT_REBINDING_TIME, [a, b, c, d, ..]) => {
                message.rebinding_secs = Some(u32::from_be_bytes([*a, *b, *c, *d]));
            }
            _ => {}
        }
        offset = end;
    }
    Ok(message)
}

fn push_option(out: &mut Vec<u8>, code: u8, value: &[u8]) {
    out.push(code);
    out.push(value.len() as u8);
    out.extend_from_slice(value);
}

fn header(kind: MessageType, xid: u32, mac: MacAddr, flags: u16) -> Vec<u8> {
    let mut message = vec![0u8; MIN_LEN];
    message[0] = 1; // BOOTREQUEST
    message[1] = 1; // Ethernet
    message[2] = 6; // hardware address length
    message[4..8].copy_from_slice(&xid.to_be_bytes());
    message[10..12].copy_from_slice(&flags.to_be_bytes());
    message[28..34].copy_from_slice(&mac.0);
    message[236..240].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    let mut options = Vec::new();
    push_option(&mut options, OPT_MESSAGE_TYPE, &[kind as u8]);
    // Client identifier: type 1 (Ethernet) followed by the MAC.
    let mut identifier = [0u8; 7];
    identifier[0] = 1;
    identifier[1..].copy_from_slice(&mac.0);
    push_option(&mut options, OPT_CLIENT_ID, &identifier);
    push_option(&mut options, OPT_PARAMETER_LIST, &[1, 3, 6, 51, 58, 59]);
    message.extend_from_slice(&options);
    message
}

/// Build a DISCOVER message.
pub fn build_discover(xid: u32, mac: MacAddr) -> Vec<u8> {
    let mut message = header(MessageType::Discover, xid, mac, 0x8000);
    message.push(OPT_END);
    message
}

/// Build a REQUEST message.
///
/// `ciaddr` is set during renewal and rebinding; `requested` and `server`
/// identify the selected offer during initial acquisition.
pub fn build_request(
    xid: u32,
    mac: MacAddr,
    ciaddr: Ipv4Addr,
    requested: Option<Ipv4Addr>,
    server: Option<Ipv4Addr>,
) -> Vec<u8> {
    let broadcast = if ciaddr.is_unspecified() { 0x8000 } else { 0 };
    let mut message = header(MessageType::Request, xid, mac, broadcast);
    message[12..16].copy_from_slice(&ciaddr.0);
    if let Some(address) = requested {
        push_option(&mut message, OPT_REQUESTED_IP, &address.0);
    }
    if let Some(server) = server {
        push_option(&mut message, OPT_SERVER_ID, &server.0);
    }
    message.push(OPT_END);
    message
}

/// A lease installed into the interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    /// Assigned address.
    pub address: Ipv4Addr,
    /// Prefix length derived from the subnet mask (or 24 by default).
    pub prefix: u8,
    /// Default gateway.
    pub gateway: Ipv4Addr,
    /// DNS server.
    pub dns: Ipv4Addr,
    /// Server that granted the lease.
    pub server: Ipv4Addr,
    /// Lease lifetime in seconds.
    pub lease_secs: u32,
}

impl Lease {
    /// Renewal time (T1) in microseconds.
    pub fn t1_us(&self) -> u64 {
        u64::from(self.lease_secs) * 500_000
    }

    /// Rebinding time (T2) in microseconds.
    pub fn t2_us(&self) -> u64 {
        u64::from(self.lease_secs) * 875_000
    }

    /// Lease expiry in microseconds.
    pub fn expiry_us(&self) -> u64 {
        u64::from(self.lease_secs) * 1_000_000
    }
}

/// Client phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// No lease; not yet asking.
    Init,
    /// DISCOVER sent, waiting for an OFFER.
    Selecting,
    /// REQUEST sent, waiting for an ACK.
    Requesting,
    /// Lease installed.
    Bound,
    /// Unicast renewal after T1.
    Renewing,
    /// Broadcast renewal after T2.
    Rebinding,
}

/// An action the caller must perform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Send these bytes from UDP port 68 to 67 (or unicast during renewal).
    Send(Vec<u8>),
    /// Install this lease in the interface and ARP cache.
    Configure(Lease),
    /// The lease was lost or refused; drop the address.
    Lost,
}

const RETRY_COUNT: u8 = 4;
const RETRY_US: u64 = 4_000_000;

/// The DHCP client state machine.
pub struct Client {
    mac: MacAddr,
    rng: SplitMix64,
    xid: u32,
    phase: Phase,
    lease: Option<Lease>,
    offered: Option<Lease>,
    deadline_us: u64,
    attempts: u8,
}

impl Client {
    /// Create a client with a deterministic transaction-id stream.
    pub fn new(mac: MacAddr, seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed);
        let xid = rng.next_u32();
        Self {
            mac,
            rng,
            xid,
            phase: Phase::Init,
            lease: None,
            offered: None,
            deadline_us: 0,
            attempts: 0,
        }
    }

    /// Current phase.
    pub const fn phase(&self) -> Phase {
        self.phase
    }

    /// Installed lease, if any.
    pub const fn lease(&self) -> Option<Lease> {
        self.lease
    }

    /// The next time [`Client::poll`] should be called with no datagram.
    pub const fn deadline_us(&self) -> u64 {
        self.deadline_us
    }

    /// Start acquisition.
    pub fn start(&mut self, now_us: u64) -> Vec<Action> {
        self.phase = Phase::Selecting;
        self.attempts = 1;
        self.deadline_us = now_us.saturating_add(RETRY_US);
        vec![Action::Send(build_discover(self.xid, self.mac))]
    }

    /// Re-draw the transaction id and start over.
    fn restart(&mut self, now_us: u64) -> Vec<Action> {
        self.xid = self.rng.next_u32();
        self.offered = None;
        self.lease = None;
        self.start(now_us)
    }

    /// Drive the state machine.
    ///
    /// `incoming` is the payload of one received DHCP datagram, if any.
    pub fn poll(&mut self, now_us: u64, incoming: Option<&[u8]>) -> Vec<Action> {
        let mut actions = Vec::new();
        if let Some(bytes) = incoming {
            if let Ok(message) = parse(bytes) {
                if message.op == 2 && message.xid == self.xid && message.chaddr == self.mac {
                    self.handle_reply(now_us, &message, &mut actions);
                }
            }
        }
        if actions.is_empty() && now_us >= self.deadline_us {
            self.handle_timeout(now_us, &mut actions);
        }
        actions
    }

    fn handle_reply(&mut self, now_us: u64, message: &Message, actions: &mut Vec<Action>) {
        match (self.phase, message.message_type) {
            (Phase::Selecting, Some(MessageType::Offer)) => {
                let server = message.server_id.unwrap_or(message.siaddr);
                let offered = lease_from(message, server);
                if offered.address.is_unspecified() {
                    return;
                }
                self.offered = Some(offered);
                self.phase = Phase::Requesting;
                self.attempts = 1;
                self.deadline_us = now_us.saturating_add(RETRY_US);
                actions.push(Action::Send(build_request(
                    self.xid,
                    self.mac,
                    Ipv4Addr::UNSPECIFIED,
                    Some(offered.address),
                    Some(server),
                )));
            }
            (Phase::Requesting, Some(MessageType::Ack)) => {
                let server = message
                    .server_id
                    .or_else(|| self.offered.map(|lease| lease.server))
                    .unwrap_or(Ipv4Addr::UNSPECIFIED);
                let lease = lease_from(message, server);
                if lease.address.is_unspecified() {
                    return;
                }
                self.lease = Some(lease);
                self.offered = None;
                self.phase = Phase::Bound;
                self.attempts = 0;
                self.deadline_us = now_us.saturating_add(lease.t1_us());
                actions.push(Action::Configure(lease));
            }
            (Phase::Requesting, Some(MessageType::Nak)) => {
                actions.extend(self.restart(now_us));
            }
            (Phase::Bound | Phase::Renewing | Phase::Rebinding, Some(MessageType::Ack)) => {
                let server = message
                    .server_id
                    .or_else(|| self.lease.map(|lease| lease.server))
                    .unwrap_or(Ipv4Addr::UNSPECIFIED);
                let lease = lease_from(message, server);
                if lease.address.is_unspecified() {
                    return;
                }
                self.lease = Some(lease);
                self.phase = Phase::Bound;
                self.attempts = 0;
                self.deadline_us = now_us.saturating_add(lease.t1_us());
                actions.push(Action::Configure(lease));
            }
            (Phase::Renewing | Phase::Rebinding, Some(MessageType::Nak)) => {
                actions.push(Action::Lost);
                actions.extend(self.restart(now_us));
            }
            _ => {}
        }
    }

    fn handle_timeout(&mut self, now_us: u64, actions: &mut Vec<Action>) {
        match self.phase {
            Phase::Selecting | Phase::Requesting => {
                if self.attempts < RETRY_COUNT {
                    self.attempts += 1;
                    self.deadline_us = now_us.saturating_add(RETRY_US);
                    let message = if self.phase == Phase::Selecting {
                        build_discover(self.xid, self.mac)
                    } else {
                        let Some(offered) = self.offered else {
                            actions.extend(self.restart(now_us));
                            return;
                        };
                        build_request(
                            self.xid,
                            self.mac,
                            Ipv4Addr::UNSPECIFIED,
                            Some(offered.address),
                            Some(offered.server),
                        )
                    };
                    actions.push(Action::Send(message));
                } else {
                    actions.push(Action::Lost);
                    actions.extend(self.restart(now_us));
                }
            }
            Phase::Bound => {
                let Some(lease) = self.lease else {
                    actions.extend(self.restart(now_us));
                    return;
                };
                self.phase = Phase::Renewing;
                self.attempts = 1;
                self.deadline_us = now_us.saturating_add(lease.t2_us() - lease.t1_us());
                actions.push(Action::Send(build_request(
                    self.xid,
                    self.mac,
                    lease.address,
                    None,
                    Some(lease.server),
                )));
            }
            Phase::Renewing => {
                let Some(lease) = self.lease else {
                    actions.extend(self.restart(now_us));
                    return;
                };
                self.phase = Phase::Rebinding;
                self.attempts = 1;
                self.deadline_us = now_us.saturating_add(RETRY_US);
                actions.push(Action::Send(build_request(
                    self.xid,
                    self.mac,
                    lease.address,
                    None,
                    None,
                )));
            }
            Phase::Rebinding => {
                let Some(lease) = self.lease else {
                    actions.extend(self.restart(now_us));
                    return;
                };
                if now_us >= lease.expiry_us() {
                    actions.push(Action::Lost);
                    actions.extend(self.restart(now_us));
                } else {
                    self.deadline_us = now_us.saturating_add(RETRY_US);
                    actions.push(Action::Send(build_request(
                        self.xid,
                        self.mac,
                        lease.address,
                        None,
                        None,
                    )));
                }
            }
            Phase::Init => {}
        }
    }
}

fn lease_from(message: &Message, server: Ipv4Addr) -> Lease {
    let mask = message
        .subnet_mask
        .unwrap_or(Ipv4Addr::new([255, 255, 255, 0]));
    Lease {
        address: message.yiaddr,
        prefix: prefix_from_mask(mask),
        gateway: message.router.unwrap_or(Ipv4Addr::UNSPECIFIED),
        dns: message.dns.unwrap_or(Ipv4Addr::UNSPECIFIED),
        server,
        lease_secs: message.lease_secs.unwrap_or(3600),
    }
}

/// Count the leading one bits of a subnet mask.
pub fn prefix_from_mask(mask: Ipv4Addr) -> u8 {
    u32::from_be_bytes(mask.0).leading_ones().min(32) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: MacAddr = MacAddr([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
    const XID: u32 = 0x1234_5678;

    /// Build a server reply with the options QEMU's slirp sends.
    fn reply(xid: u32, kind: MessageType, yiaddr: Ipv4Addr) -> Vec<u8> {
        let mut message = vec![0u8; MIN_LEN];
        message[0] = 2;
        message[1] = 1;
        message[2] = 6;
        message[4..8].copy_from_slice(&xid.to_be_bytes());
        message[16..20].copy_from_slice(&yiaddr.0);
        message[20..24].copy_from_slice(&Ipv4Addr::QEMU_GATEWAY.0);
        message[28..34].copy_from_slice(&MAC.0);
        message[236..240].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
        let mut options = Vec::new();
        push_option(&mut options, OPT_MESSAGE_TYPE, &[kind as u8]);
        push_option(&mut options, OPT_SERVER_ID, &Ipv4Addr::QEMU_GATEWAY.bytes());
        push_option(&mut options, OPT_SUBNET_MASK, &[255, 255, 255, 0]);
        push_option(&mut options, OPT_ROUTER, &Ipv4Addr::QEMU_GATEWAY.bytes());
        push_option(&mut options, OPT_DNS, &Ipv4Addr::QEMU_DNS.bytes());
        push_option(&mut options, OPT_LEASE_TIME, &3600u32.to_be_bytes());
        message.extend_from_slice(&options);
        message.push(OPT_END);
        message
    }

    // A DHCP OFFER captured from QEMU 11 slirp (`-netdev user`), payload after
    // the UDP header: boopreply for 10.0.2.15 with router 10.0.2.2, DNS
    // 10.0.2.3 and a 24-hour lease.
    const CAPTURED_OFFER: &str = "02010600368aed8600000000000000000a00020f0a00020200000000525400123456000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000006382536335010236040a0002020104ffffff0003040a00020206040a000203330400015180ff00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";

    fn decode(hex: &str) -> Vec<u8> {
        fn digit(byte: u8) -> u8 {
            match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                _ => 0,
            }
        }
        let raw = hex.as_bytes();
        let mut bytes = Vec::with_capacity(raw.len() / 2);
        let mut index = 0;
        while index + 1 < raw.len() {
            bytes.push(digit(raw[index]) << 4 | digit(raw[index + 1]));
            index += 2;
        }
        bytes
    }

    #[test]
    fn parses_a_captured_offer() {
        let message = parse(&decode(CAPTURED_OFFER)).unwrap();
        assert_eq!(message.op, 2);
        assert_eq!(message.xid, 0x368a_ed86);
        assert_eq!(message.message_type, Some(MessageType::Offer));
        assert_eq!(message.yiaddr, Ipv4Addr::new([10, 0, 2, 15]));
        assert_eq!(message.siaddr, Ipv4Addr::QEMU_GATEWAY);
        assert_eq!(message.chaddr, MAC);
        assert_eq!(message.router, Some(Ipv4Addr::QEMU_GATEWAY));
        assert_eq!(message.dns, Some(Ipv4Addr::QEMU_DNS));
        assert_eq!(message.lease_secs, Some(86_400));
    }

    #[test]
    fn discover_is_broadcast_and_well_formed() {
        let discover = build_discover(XID, MAC);
        assert!(discover.len() >= MIN_LEN + 3);
        let parsed = parse(&discover).unwrap();
        assert_eq!(parsed.op, 1);
        assert_eq!(parsed.xid, XID);
        assert_eq!(parsed.message_type, Some(MessageType::Discover));
        assert_eq!(parsed.flags & 0x8000, 0x8000);
    }

    #[test]
    fn request_carries_address_and_server() {
        let ip = Ipv4Addr::new([10, 0, 2, 15]);
        let message = build_request(
            XID,
            MAC,
            Ipv4Addr::UNSPECIFIED,
            Some(ip),
            Some(Ipv4Addr::QEMU_GATEWAY),
        );
        let parsed = parse(&message).unwrap();
        assert_eq!(parsed.message_type, Some(MessageType::Request));
        assert_eq!(parsed.xid, XID);
    }

    #[test]
    fn parses_a_server_offer() {
        let bytes = reply(XID, MessageType::Offer, Ipv4Addr::new([10, 0, 2, 15]));
        let message = parse(&bytes).unwrap();
        assert_eq!(message.message_type, Some(MessageType::Offer));
        assert_eq!(message.yiaddr, Ipv4Addr::new([10, 0, 2, 15]));
        assert_eq!(message.router, Some(Ipv4Addr::QEMU_GATEWAY));
        assert_eq!(message.dns, Some(Ipv4Addr::QEMU_DNS));
        assert_eq!(message.lease_secs, Some(3600));
    }

    #[test]
    fn full_acquisition_installs_a_lease() {
        let mut client = Client::new(MAC, 42);
        let start = client.start(0);
        let Action::Send(discover) = &start[0] else {
            panic!("expected a DISCOVER");
        };
        let xid = parse(discover).unwrap().xid;

        let offer = reply(xid, MessageType::Offer, Ipv4Addr::new([10, 0, 2, 15]));
        let actions = client.poll(1_000, Some(&offer));
        assert!(matches!(actions[0], Action::Send(_)));
        assert_eq!(client.phase(), Phase::Requesting);

        let ack = reply(xid, MessageType::Ack, Ipv4Addr::new([10, 0, 2, 15]));
        let actions = client.poll(2_000, Some(&ack));
        let Action::Configure(lease) = actions[0] else {
            panic!("expected a lease");
        };
        assert_eq!(lease.address, Ipv4Addr::new([10, 0, 2, 15]));
        assert_eq!(lease.prefix, 24);
        assert_eq!(client.phase(), Phase::Bound);
    }

    #[test]
    fn nak_restarts_discovery() {
        let mut client = Client::new(MAC, 7);
        let start = client.start(0);
        let Action::Send(discover) = &start[0] else {
            panic!();
        };
        let xid = parse(discover).unwrap().xid;
        let offer = reply(xid, MessageType::Offer, Ipv4Addr::new([10, 0, 2, 15]));
        client.poll(10, Some(&offer));
        let nak = reply(xid, MessageType::Nak, Ipv4Addr::UNSPECIFIED);
        let actions = client.poll(20, Some(&nak));
        assert!(actions
            .iter()
            .any(|action| matches!(action, Action::Send(_))));
        assert_eq!(client.phase(), Phase::Selecting);
    }

    #[test]
    fn renewal_timer_fires_at_t1() {
        let mut client = Client::new(MAC, 9);
        let start = client.start(0);
        let Action::Send(discover) = &start[0] else {
            panic!();
        };
        let xid = parse(discover).unwrap().xid;
        client.poll(
            1,
            Some(&reply(
                xid,
                MessageType::Offer,
                Ipv4Addr::new([10, 0, 2, 15]),
            )),
        );
        let actions = client.poll(
            2,
            Some(&reply(xid, MessageType::Ack, Ipv4Addr::new([10, 0, 2, 15]))),
        );
        let Action::Configure(_) = actions[0] else {
            panic!();
        };
        // The offer carries a 3600 s lease, so T1 is 1800 s.
        let deadline = client.deadline_us();
        assert!(client.poll(deadline - 1, None).is_empty());
        let actions = client.poll(deadline, None);
        assert!(matches!(actions[0], Action::Send(_)));
        assert_eq!(client.phase(), Phase::Renewing);
    }

    #[test]
    fn malformed_options_do_not_panic() {
        let mut bytes = vec![0u8; MIN_LEN];
        bytes[236..240].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
        bytes.push(OPT_MESSAGE_TYPE);
        bytes.push(200);
        assert!(parse(&bytes).is_ok());
        assert_eq!(parse(&[0u8; 10]), Err(NetError::Truncated));
    }

    proptest::proptest! {
        #[test]
        fn parse_never_panics(bytes in proptest::collection::vec(0u8..=255, 0..512)) {
            let _ = parse(&bytes);
        }
    }
}
