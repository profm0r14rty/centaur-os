//! The kernel network stack: device polling, ARP, IPv4, ICMP, UDP, DHCP, DNS.
//!
//! Protocol parsing and building live in `centaur-net`; this module owns the
//! mutable state (interface configuration, ARP cache, DHCP client, DNS cache,
//! and the pending synchronous exchanges used by boot self-tests) and the glue
//! to the virtio-net driver.
//!
//! There is deliberately no receive thread here. Polling the device is
//! explicit: a caller that needs the network calls [`poll`] in a loop, and the
//! TCP service thread calls it from its idle loop. That keeps boot self-tests
//! deterministic and interrupt context free of protocol work.

use alloc::vec::Vec;

use centaur_log::{info, warn};
use centaur_net::arp::{self, ArpCache, Operation};
use centaur_net::dhcp::{self, Action as DhcpAction, Client as DhcpClient, Lease};
use centaur_net::dns::{self, DnsCache};
use centaur_net::ethernet::{self, ETHERTYPE_ARP, ETHERTYPE_IPV4};
use centaur_net::ipv4::{self, RouteTable, PROTO_ICMP, PROTO_UDP};
use centaur_net::{icmp, udp, Ipv4Addr, MacAddr, NetDevice, NetError};
use centaur_trace::events;

use crate::hoofprint::trace;
use crate::sync::Mutex;
use crate::timer;
use crate::virtio_net;

/// ARP cache slots.
const ARP_CACHE_SLOTS: usize = 16;
/// DNS cache slots.
const DNS_CACHE_SLOTS: usize = 8;
/// Largest frame the stack builds or accepts.
const FRAME_BUFFER: usize = 2048;
/// Default ARP cache lifetime in microseconds.
const ARP_TTL_US: u64 = 60 * 1_000_000;
/// Default IPv4 time to live.
const DEFAULT_TTL: u8 = 64;
/// Ping payload.
const PING_PAYLOAD: &[u8] = b"centaur-ping";

/// Name resolved by the hermetic `net-stack` gate. The `.test` TLD is
/// reserved by RFC 6761, so it can never collide with a real internet name.
#[cfg(feature = "qtest-net-stack")]
const TEST_DNS_NAME: &str = "centaur.test";
/// Port of the host-side test DNS server started by `xtask`.
#[cfg(feature = "qtest-net-stack")]
const TEST_DNS_PORT: u16 = 5353;

/// Interface configuration.
#[derive(Clone, Copy, Debug)]
pub struct Interface {
    /// Our MAC address.
    pub mac: MacAddr,
    /// Our IPv4 address (unspecified before DHCP).
    pub ip: Ipv4Addr,
    /// Prefix length.
    pub prefix: u8,
    /// Default gateway.
    pub gateway: Ipv4Addr,
    /// DNS server learned from DHCP.
    pub dns: Ipv4Addr,
}

impl Interface {
    /// A minimal interface before DHCP has configured an address.
    pub const fn unconfigured(mac: MacAddr) -> Self {
        Self {
            mac,
            // QEMU user networking's default guest address. DHCP replaces it
            // before the link is used for real traffic; the MG 11.1 gate needs
            // a non-zero sender address for the gateway to answer ARP.
            ip: Ipv4Addr::new([10, 0, 2, 15]),
            prefix: 24,
            gateway: Ipv4Addr::QEMU_GATEWAY,
            dns: Ipv4Addr::QEMU_DNS,
        }
    }

    /// The interface's routing table.
    pub const fn routes(&self) -> RouteTable {
        RouteTable::new(self.ip, self.prefix, self.gateway)
    }
}

/// A pending ICMP echo request.
struct PendingEcho {
    identifier: u16,
    sequence: u16,
    reply: Option<u64>,
}

/// A pending synchronous UDP exchange.
struct PendingUdp {
    source_port: u16,
    remote_ip: Ipv4Addr,
    remote_port: u16,
    reply: Option<Vec<u8>>,
}

/// State owned by the protocol stack rather than the interface.
struct Stack {
    arp: ArpCache<ARP_CACHE_SLOTS>,
    dns_cache: DnsCache<DNS_CACHE_SLOTS>,
    pending_udp: Option<PendingUdp>,
    pending_echo: Option<PendingEcho>,
    dhcp_inbox: Option<Vec<u8>>,
    /// Test override for the resolver endpoint. `None` means "use the DNS
    /// server learned over DHCP on the standard port", which is the production
    /// behaviour.
    resolver: Option<(Ipv4Addr, u16)>,
    next_dns_id: u16,
    next_identification: u16,
    fragments_dropped: u64,
}

static INTERFACE: Mutex<Option<Interface>> = Mutex::new(None);
static STACK: Mutex<Stack> = Mutex::new(Stack {
    arp: ArpCache::new(),
    dns_cache: DnsCache::new(),
    pending_udp: None,
    pending_echo: None,
    dhcp_inbox: None,
    resolver: None,
    next_dns_id: 0x4000,
    next_identification: 1,
    fragments_dropped: 0,
});

/// Current interface configuration, if networking initialised.
pub fn interface() -> Option<Interface> {
    *INTERFACE.lock()
}

/// Install a configuration learned from DHCP.
pub fn set_interface(interface: Interface) {
    *INTERFACE.lock() = Some(interface);
}

/// Initialise the stack on the first virtio-net function.
pub fn init() -> bool {
    let Some(device) = virtio_net::device() else {
        return false;
    };
    let interface = Interface::unconfigured(device.mac());
    *INTERFACE.lock() = Some(interface);
    info!(
        target: "net",
        "interface up: mac {} mtu {}",
        interface.mac,
        device.mtu()
    );
    true
}

/// Initialise the interface, acquire a DHCP lease, and start the socket
/// service thread. Called once from the normal boot path.
pub fn bring_up() {
    if !init() {
        return;
    }
    if let Some(lease) = dhcp_acquire(5_000) {
        crate::kprintln!(
            "QTEST: dhcp ok ip={} prefix={} gateway={} dns={} server={} lease={}",
            lease.address,
            lease.prefix,
            lease.gateway,
            lease.dns,
            lease.server,
            lease.lease_secs
        );
    } else {
        warn!(target: "net", "DHCP did not complete; userland starts unconfigured");
    }
    crate::socket::start_service();
}

/// The current time in microseconds.
pub fn now_us() -> u64 {
    timer::ticks().saturating_mul(1_000)
}

/// Allocate the next IPv4 identification value.
fn next_identification() -> u16 {
    let mut stack = STACK.lock();
    let value = stack.next_identification;
    stack.next_identification = stack.next_identification.wrapping_add(1);
    value
}

/// Build and transmit one Ethernet frame.
fn transmit(
    device: &dyn NetDevice,
    destination: MacAddr,
    ethertype: u16,
    payload: &[u8],
) -> Result<(), NetError> {
    let mut frame = [0u8; FRAME_BUFFER];
    let length = ethernet::build(&mut frame, destination, device.mac(), ethertype, payload)?;
    trace!(events::NET_TX, length, ethertype, 0);
    device.transmit(&frame[..length])
}

/// Send an ARP request for `target`.
pub fn send_arp_request(target: Ipv4Addr) -> Result<(), NetError> {
    let Some(device) = virtio_net::device() else {
        return Err(NetError::Device);
    };
    let interface = interface().ok_or(NetError::Device)?;
    let mut frame = [0u8; FRAME_BUFFER];
    let length = arp::build_request(&mut frame, interface.mac, interface.ip, target)?;
    device.transmit(&frame[..length])
}

/// Send an ARP reply for a request addressed to us.
fn send_arp_reply(
    device: &dyn NetDevice,
    target_mac: MacAddr,
    target_ip: Ipv4Addr,
    our_mac: MacAddr,
    our_ip: Ipv4Addr,
) -> Result<(), NetError> {
    let mut frame = [0u8; FRAME_BUFFER];
    let length = arp::build_reply(&mut frame, our_mac, our_ip, target_mac, target_ip)?;
    device.transmit(&frame[..length])
}

/// Send an IPv4 datagram to `destination`, resolving the next hop.
///
/// `destination` is the final IP address; the Ethernet address comes from the
/// ARP cache (or the broadcast address for broadcast destinations).
pub fn send_ipv4(
    destination: Ipv4Addr,
    protocol: u8,
    payload: &[u8],
    source_override: Option<Ipv4Addr>,
) -> Result<(), NetError> {
    let Some(device) = virtio_net::device() else {
        return Err(NetError::Device);
    };
    let interface = interface().ok_or(NetError::Device)?;
    let source = source_override.unwrap_or(interface.ip);
    let mut datagram = [0u8; FRAME_BUFFER];
    let length = ipv4::build(
        &mut datagram,
        source,
        destination,
        protocol,
        DEFAULT_TTL,
        next_identification(),
        payload,
    )?;
    let destination_mac = if destination.is_broadcast() || destination.is_multicast() {
        MacAddr::BROADCAST
    } else {
        let table = interface.routes();
        let next_hop = table.next_hop(destination).ok_or(NetError::Unresolved)?;
        resolve(next_hop, 2_000).ok_or(NetError::Unresolved)?
    };
    transmit(device, destination_mac, ETHERTYPE_IPV4, &datagram[..length])
}

/// Send a UDP datagram.
pub fn send_udp(
    destination: Ipv4Addr,
    source_port: u16,
    destination_port: u16,
    payload: &[u8],
    source_override: Option<Ipv4Addr>,
) -> Result<(), NetError> {
    let interface = interface().ok_or(NetError::Device)?;
    let source = source_override.unwrap_or(interface.ip);
    let mut datagram = [0u8; FRAME_BUFFER];
    let length = udp::build(
        &mut datagram,
        source,
        destination,
        source_port,
        destination_port,
        payload,
    )?;
    // RFC 768 permits a zero checksum over IPv4; a DHCP client with an
    // unspecified source address uses that form.
    if source.is_unspecified() {
        datagram[6..8].fill(0);
    }
    send_ipv4(destination, PROTO_UDP, &datagram[..length], Some(source))
}

/// Handle one received Ethernet frame.
fn dispatch(device: &dyn NetDevice, frame: &[u8]) {
    let parsed = match ethernet::parse(frame) {
        Ok(parsed) => parsed,
        Err(_) => return,
    };
    match parsed.ethertype {
        ETHERTYPE_ARP => handle_arp(device, parsed.payload),
        ETHERTYPE_IPV4 => handle_ipv4(parsed.payload),
        _ => {}
    }
}

/// Handle an ARP payload: learn from every packet, answer requests for us.
fn handle_arp(device: &dyn NetDevice, payload: &[u8]) {
    let Ok(packet) = arp::Packet::parse(payload) else {
        return;
    };
    if !packet.sender_mac.is_zero() && !packet.sender_ip.is_unspecified() {
        let now = now_us();
        STACK
            .lock()
            .arp
            .insert(packet.sender_ip, packet.sender_mac, now, ARP_TTL_US);
    }
    let Some(interface) = interface() else {
        return;
    };
    if packet.target_ip != interface.ip || interface.ip.is_unspecified() {
        return;
    }
    match packet.operation {
        Operation::Request => {
            if let Err(error) = send_arp_reply(
                device,
                packet.sender_mac,
                packet.sender_ip,
                interface.mac,
                interface.ip,
            ) {
                warn!(target: "net", "ARP reply failed: {error}");
            }
        }
        Operation::Reply => {}
    }
}

/// Handle an IPv4 datagram.
fn handle_ipv4(bytes: &[u8]) {
    let packet = match ipv4::parse(bytes) {
        Ok(packet) => packet,
        Err(NetError::Fragmented) => {
            let dropped = {
                let mut stack = STACK.lock();
                stack.fragments_dropped += 1;
                stack.fragments_dropped
            };
            if dropped == 1 {
                warn!(target: "net", "dropping IP fragments (reassembly not implemented)");
            }
            return;
        }
        Err(_) => return,
    };
    let Some(interface) = interface() else {
        return;
    };
    if !packet.header.destination.is_broadcast()
        && packet.header.destination != interface.ip
        && !packet.header.destination.is_multicast()
    {
        return;
    }
    match packet.header.protocol {
        PROTO_ICMP => handle_icmp(&packet, interface),
        ipv4::PROTO_TCP => crate::socket::handle_tcp(&packet),
        PROTO_UDP => handle_udp(&packet),
        _ => {}
    }
}

/// Handle ICMP: answer echo requests and match echo replies.
fn handle_icmp(packet: &ipv4::Packet<'_>, interface: Interface) {
    let Ok(message) = icmp::parse(packet.payload) else {
        return;
    };
    match message.kind {
        icmp::ECHO_REQUEST => {
            if !icmp::is_for_us(packet.header.destination, interface.ip) {
                return;
            }
            let Some(identifier) = message.identifier() else {
                return;
            };
            let Some(sequence) = message.sequence() else {
                return;
            };
            let mut reply = [0u8; 512];
            let Ok(length) = icmp::build_reply(&mut reply, identifier, sequence, message.payload)
            else {
                return;
            };
            if let Err(error) = send_ipv4(packet.header.source, PROTO_ICMP, &reply[..length], None)
            {
                warn!(target: "net", "ICMP reply failed: {error}");
            }
        }
        icmp::ECHO_REPLY => {
            let Some(identifier) = message.identifier() else {
                return;
            };
            let Some(sequence) = message.sequence() else {
                return;
            };
            let mut stack = STACK.lock();
            if let Some(pending) = stack.pending_echo.as_mut() {
                if pending.identifier == identifier && pending.sequence == sequence {
                    pending.reply = Some(now_us());
                }
            }
        }
        _ => {}
    }
}

/// Handle UDP: DHCP, pending synchronous exchanges, and anything else.
fn handle_udp(packet: &ipv4::Packet<'_>) {
    let Ok(datagram) = udp::parse(
        packet.payload,
        packet.header.source,
        packet.header.destination,
    ) else {
        return;
    };
    if datagram.destination_port == dhcp::CLIENT_PORT {
        let mut stack = STACK.lock();
        stack.dhcp_inbox = Some(datagram.payload.to_vec());
        return;
    }
    let mut stack = STACK.lock();
    if let Some(pending) = stack.pending_udp.as_mut() {
        if pending.source_port == datagram.destination_port
            && pending.remote_port == datagram.source_port
            && (pending.remote_ip == packet.header.source
                || pending.remote_ip == Ipv4Addr::UNSPECIFIED)
        {
            pending.reply = Some(datagram.payload.to_vec());
            pending.remote_ip = packet.header.source;
        }
    } else {
        drop(stack);
        warn!(
            target: "net",
            "UDP {} -> {}: {} byte(s) with no listener",
            datagram.source_port,
            datagram.destination_port,
            datagram.payload.len()
        );
    }
}

/// Receive at most one frame and dispatch it.
pub fn poll() -> bool {
    let Some(device) = virtio_net::device() else {
        return false;
    };
    let mut frame = [0u8; FRAME_BUFFER];
    let Some(length) = virtio_net::receive(&mut frame, 0) else {
        return false;
    };
    if length >= ethernet::HEADER_LEN {
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        trace!(events::NET_RX, length, ethertype, 0);
        dispatch(device, &frame[..length]);
        true
    } else {
        false
    }
}

/// Poll until at least one frame arrives or the deadline passes.
pub fn poll_wait(timeout_ms: u64) -> bool {
    let Some(device) = virtio_net::device() else {
        return false;
    };
    let mut frame = [0u8; FRAME_BUFFER];
    let Some(length) = virtio_net::receive(&mut frame, timeout_ms) else {
        return false;
    };
    if length >= ethernet::HEADER_LEN {
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        trace!(events::NET_RX, length, ethertype, 0);
        dispatch(device, &frame[..length]);
        true
    } else {
        false
    }
}

/// Look up a MAC address, transmitting an ARP request when it is unknown.
pub fn resolve(target: Ipv4Addr, timeout_ms: u64) -> Option<MacAddr> {
    if target.is_broadcast() || target.is_multicast() {
        return Some(MacAddr::BROADCAST);
    }
    if let Some(mac) = STACK.lock().arp.lookup(target, now_us()) {
        return Some(mac);
    }
    if let Err(error) = send_arp_request(target) {
        warn!(target: "net", "ARP request failed: {error}");
        return None;
    }
    let deadline = timer::ticks().saturating_add(timeout_ms);
    loop {
        if let Some(mac) = STACK.lock().arp.lookup(target, now_us()) {
            return Some(mac);
        }
        if timer::ticks() >= deadline {
            return None;
        }
        poll_wait(10);
    }
}

/// Fill in the MAC address of a cached ARP entry (for diagnostics).
pub fn cached_mac(ip: Ipv4Addr) -> Option<MacAddr> {
    STACK.lock().arp.lookup(ip, now_us())
}

/// Expire stale ARP and DNS entries.
pub fn age_caches() {
    let now = now_us();
    let mut stack = STACK.lock();
    stack.arp.expire(now);
    stack.dns_cache.expire(now);
}

/// One synchronous UDP request/response exchange.
///
/// Only one exchange may be in flight; the stack's boot self-tests and the DNS
/// resolver are single-threaded. TCP service traffic does not use this path.
pub fn udp_exchange(
    destination: Ipv4Addr,
    source_port: u16,
    destination_port: u16,
    payload: &[u8],
    timeout_ms: u64,
    source_override: Option<Ipv4Addr>,
) -> Result<Vec<u8>, NetError> {
    {
        let mut stack = STACK.lock();
        if stack.pending_udp.is_some() {
            return Err(NetError::Device);
        }
        stack.pending_udp = Some(PendingUdp {
            source_port,
            remote_ip: destination,
            remote_port: destination_port,
            reply: None,
        });
    }
    if let Err(error) = send_udp(
        destination,
        source_port,
        destination_port,
        payload,
        source_override,
    ) {
        STACK.lock().pending_udp = None;
        return Err(error);
    }
    let deadline = timer::ticks().saturating_add(timeout_ms);
    loop {
        if let Some(reply) = STACK
            .lock()
            .pending_udp
            .as_mut()
            .and_then(|p| p.reply.take())
        {
            STACK.lock().pending_udp = None;
            return Ok(reply);
        }
        if timer::ticks() >= deadline {
            STACK.lock().pending_udp = None;
            return Err(NetError::Timeout);
        }
        poll_wait(10);
    }
}

/// Send an ICMP echo request and wait for the matching reply.
///
/// Returns the round-trip time in microseconds.
pub fn ping(destination: Ipv4Addr, identifier: u16, sequence: u16, timeout_ms: u64) -> Option<u32> {
    {
        let mut stack = STACK.lock();
        if stack.pending_echo.is_some() {
            return None;
        }
        stack.pending_echo = Some(PendingEcho {
            identifier,
            sequence,
            reply: None,
        });
    }
    let mut payload = [0u8; 64];
    let length = PING_PAYLOAD.len();
    payload[..length].copy_from_slice(PING_PAYLOAD);
    let mut request = [0u8; 512];
    let Ok(request_length) =
        icmp::build_request(&mut request, identifier, sequence, &payload[..length])
    else {
        STACK.lock().pending_echo = None;
        return None;
    };
    let started = now_us();
    if let Err(error) = send_ipv4(destination, PROTO_ICMP, &request[..request_length], None) {
        warn!(target: "net", "echo request failed: {error}");
        STACK.lock().pending_echo = None;
        return None;
    }
    let deadline = timer::ticks().saturating_add(timeout_ms);
    loop {
        let reply = STACK
            .lock()
            .pending_echo
            .as_mut()
            .and_then(|pending| pending.reply.take());
        if let Some(received) = reply {
            STACK.lock().pending_echo = None;
            return Some(received.saturating_sub(started) as u32);
        }
        if timer::ticks() >= deadline {
            STACK.lock().pending_echo = None;
            return None;
        }
        poll_wait(10);
    }
}

/// Run the DHCP client until it installs a lease.
pub fn dhcp_acquire(timeout_ms: u64) -> Option<Lease> {
    let interface = interface()?;
    let seed = timer::now_ns() ^ u64::from(interface.mac.0[5]) << 32;
    let mut client = DhcpClient::new(interface.mac, seed);
    let started = now_us();
    let deadline = timer::ticks().saturating_add(timeout_ms);
    let mut actions = client.start(started);
    loop {
        let now = now_us();
        for action in actions.drain(..) {
            match action {
                DhcpAction::Send(message) => {
                    let destination = dhcp_destination(&message, &client);
                    if let Err(error) = send_udp(
                        destination,
                        dhcp::CLIENT_PORT,
                        dhcp::SERVER_PORT,
                        &message,
                        Some(Ipv4Addr::UNSPECIFIED),
                    ) {
                        warn!(target: "net", "DHCP send failed: {error}");
                    }
                }
                DhcpAction::Configure(lease) => {
                    set_interface(Interface {
                        mac: interface.mac,
                        ip: lease.address,
                        prefix: lease.prefix,
                        gateway: lease.gateway,
                        dns: lease.dns,
                    });
                    return Some(lease);
                }
                DhcpAction::Lost => {
                    warn!(target: "net", "DHCP lease lost");
                }
            }
        }
        if timer::ticks() >= deadline {
            return None;
        }
        let inbox = STACK.lock().dhcp_inbox.take();
        if inbox.is_some() {
            actions = client.poll(now, inbox.as_deref());
        } else {
            poll_wait(10);
            actions = client.poll(now_us(), None);
        }
    }
}

/// Choose the destination for a DHCP action.
fn dhcp_destination(message: &[u8], client: &DhcpClient) -> Ipv4Addr {
    let ciaddr = dhcp::parse(message)
        .map(|parsed| parsed.ciaddr)
        .unwrap_or(Ipv4Addr::UNSPECIFIED);
    if ciaddr.is_unspecified() {
        Ipv4Addr::BROADCAST
    } else if client.phase() == dhcp::Phase::Renewing {
        client
            .lease()
            .map(|lease| lease.server)
            .filter(|server| !server.is_unspecified())
            .unwrap_or(Ipv4Addr::BROADCAST)
    } else {
        Ipv4Addr::BROADCAST
    }
}

/// Override the DNS endpoint used by [`resolve_name`].
///
/// Production code never calls this: the DHCP-provided server on port 53 stays
/// the default. The hermetic `net-stack` test points the resolver at the
/// host-side test DNS server (reachable as `10.0.2.2:5353` under QEMU user
/// networking) so no test depends on a real upstream resolver.
pub fn set_resolver(server: Ipv4Addr, port: u16) {
    STACK.lock().resolver = Some((server, port));
}

/// Resolve a name through the configured DNS server.
pub fn resolve_name(name: &str, timeout_ms: u64) -> Option<Ipv4Addr> {
    let now = now_us();
    if let Some(address) = STACK.lock().dns_cache.lookup(name, now) {
        return Some(address);
    }
    let interface = interface()?;
    let (server, port) = STACK.lock().resolver.unwrap_or((interface.dns, dns::PORT));
    if server.is_unspecified() {
        return None;
    }
    let id = {
        let mut stack = STACK.lock();
        let id = stack.next_dns_id;
        stack.next_dns_id = stack.next_dns_id.wrapping_add(1);
        id
    };
    let mut query = [0u8; 512];
    let length = dns::build_query(&mut query, id, name).ok()?;
    let source_port = 40_000u16.wrapping_add(id & 0x3FF);
    let reply = udp_exchange(
        server,
        source_port,
        port,
        &query[..length],
        timeout_ms,
        None,
    )
    .ok()?;
    let response = dns::parse_response(&reply).ok()?;
    if response.id != id || response.rcode != 0 || response.truncated {
        return None;
    }
    let (address, ttl) = response.addresses.first().copied()?;
    STACK.lock().dns_cache.insert(name, address, now_us(), ttl);
    Some(address)
}

/// Statistics for `ifconfig` and diagnostics.
#[derive(Clone, Copy, Debug, Default)]
pub struct Statistics {
    /// Fragments dropped because reassembly is absent.
    pub fragments_dropped: u64,
    /// Live ARP entries.
    pub arp_entries: usize,
    /// Live DNS cache entries.
    pub dns_entries: usize,
}

/// Sample the stack counters.
pub fn statistics() -> Statistics {
    let now = now_us();
    let stack = STACK.lock();
    Statistics {
        fragments_dropped: stack.fragments_dropped,
        arp_entries: stack.arp.len(now),
        dns_entries: stack.dns_cache.len(now),
    }
}

#[cfg(feature = "qtest-net-arp")]
/// MG 11.1 gate: resolve the QEMU user-net gateway's MAC with ARP.
pub fn self_test_arp() -> bool {
    let Some(interface) = interface() else {
        warn!(target: "net", "no interface for the ARP self-test");
        return false;
    };
    crate::kprintln!("QTEST: arp requesting {}", Ipv4Addr::QEMU_GATEWAY);
    let Some(mac) = resolve(Ipv4Addr::QEMU_GATEWAY, 3_000) else {
        warn!(target: "net", "ARP resolution timed out");
        return false;
    };
    if mac.is_zero() || mac.is_broadcast() || mac.is_group() {
        warn!(target: "net", "ARP returned an invalid MAC {mac}");
        return false;
    }
    crate::kprintln!(
        "QTEST: net arp ok ip={} mac={} local={}",
        Ipv4Addr::QEMU_GATEWAY,
        mac,
        interface.mac
    );
    true
}

#[cfg(feature = "qtest-net-arp")]
/// Run the MG 11.1 network gate.
pub fn run_arp_qtest() {
    if !init() || !self_test_arp() {
        crate::kprintln!("QTEST: net arp FAILED");
        crate::cpu::halt_loop();
    }
    crate::kprintln!("QTEST: boot ok");
    crate::cpu::isa_debug_exit(crate::cpu::QTEST_NET_ARP);
}

#[cfg(feature = "qtest-net-stack")]
/// MG 11.2 gate: DHCP, ping the gateway, and resolve a name.
pub fn run_stack_qtest() {
    if !init() {
        crate::kprintln!("QTEST: net stack FAILED no interface");
        crate::cpu::halt_loop();
    }
    let Some(lease) = dhcp_acquire(10_000) else {
        crate::kprintln!("QTEST: net stack FAILED dhcp");
        crate::cpu::halt_loop();
    };
    crate::kprintln!(
        "QTEST: dhcp ok ip={} prefix={} gateway={} dns={} server={} lease={}",
        lease.address,
        lease.prefix,
        lease.gateway,
        lease.dns,
        lease.server,
        lease.lease_secs
    );
    let rtt = ping(Ipv4Addr::QEMU_GATEWAY, 0xCAFE, 1, 3_000);
    let Some(rtt) = rtt else {
        crate::kprintln!("QTEST: net stack FAILED ping");
        crate::cpu::halt_loop();
    };
    crate::kprintln!(
        "QTEST: ping ok dst={} rtt_us={}",
        Ipv4Addr::QEMU_GATEWAY,
        rtt
    );
    // Hermetic resolver: the host-side test DNS server is bound to loopback
    // and reached through the QEMU user-net host alias, so this test never
    // queries the real DHCP server or the internet.
    set_resolver(Ipv4Addr::QEMU_GATEWAY, TEST_DNS_PORT);
    let name = TEST_DNS_NAME;
    let Some(address) = resolve_name(name, 8_000) else {
        crate::kprintln!("QTEST: net stack FAILED dns");
        crate::cpu::halt_loop();
    };
    if address != Ipv4Addr::new([192, 0, 2, 10]) {
        crate::kprintln!("QTEST: net stack FAILED dns answer {}", address);
        crate::cpu::halt_loop();
    }
    crate::kprintln!("QTEST: dns ok name={} ip={}", name, address);
    let stats = statistics();
    crate::kprintln!(
        "QTEST: net stack ok arp={} dns={} fragments={}",
        stats.arp_entries,
        stats.dns_entries,
        stats.fragments_dropped
    );
    crate::kprintln!("QTEST: boot ok");
    crate::cpu::isa_debug_exit(crate::cpu::QTEST_NET_STACK);
}

#[cfg(feature = "qtest-net-tcp")]
/// MG 11.3 gate: a 10 MiB TCP transfer over an in-kernel loopback.
///
/// Every segment is encoded as a real IPv4/TCP datagram, parsed back (which
/// verifies the TCP checksum), and fed to the peer socket. The received byte
/// stream is checked against the generator and hashed with FNV-1a-64.
pub fn run_tcp_qtest() {
    use centaur_net::tcp::{Config, Endpoint as TcpEndpoint, Socket, State};

    const CLIENT: Ipv4Addr = Ipv4Addr::new([10, 0, 0, 1]);
    const SERVER: Ipv4Addr = Ipv4Addr::new([10, 0, 0, 2]);
    const PORT: u16 = 80;
    const TOTAL: u64 = 10 * 1024 * 1024;

    let config = Config {
        mss: 1460,
        rcv_cap: 256 * 1024,
        snd_cap: 256 * 1024,
        nagle: false,
        time_wait_us: 200_000,
        rto_initial_us: 1_000_000,
        rto_min_us: 1_000_000,
        rto_max_us: 60_000_000,
        rto_granularity_us: 1_000,
    };
    let mut client = Socket::new_active(
        config,
        TcpEndpoint::new(CLIENT, 40_000),
        TcpEndpoint::new(SERVER, PORT),
        centaur_net::tcp::seq::Seq(1_000),
        0,
    );
    let mut server = Socket::new_passive(
        config,
        TcpEndpoint::new(SERVER, PORT),
        centaur_net::tcp::seq::Seq(0x4000),
    );
    let mut now = 0u64;
    let mut identification = 1u16;
    let mut checksum_errors = 0u64;
    let mut segments = 0u64;

    // Deliver one segment from `from` to `to`, if one is pending.
    let deliver = |from: &mut Socket,
                   to: &mut Socket,
                   now: u64,
                   identification: &mut u16,
                   checksum_errors: &mut u64,
                   segments: &mut u64|
     -> bool {
        let mut tcp = [0u8; 2048];
        let Some(length) = from.poll_transmit(now, &mut tcp) else {
            return false;
        };
        let (src, dst) = (from.local().address, from.remote().address);
        let mut ip = [0u8; 2048];
        let Ok(total) = ipv4::build(
            &mut ip,
            src,
            dst,
            ipv4::PROTO_TCP,
            64,
            *identification,
            &tcp[..length],
        ) else {
            return true;
        };
        *identification = identification.wrapping_add(1);
        let Ok(packet) = ipv4::parse(&ip[..total]) else {
            *checksum_errors += 1;
            return true;
        };
        match centaur_net::tcp::segment::parse(
            packet.header.source,
            packet.header.destination,
            packet.payload,
        ) {
            Ok(segment) => {
                *segments += 1;
                let _ = to.input(now, packet.header.source, segment);
            }
            Err(_) => *checksum_errors += 1,
        }
        true
    };

    // Handshake.
    for _ in 0..10_000 {
        if client
            .next_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            client.on_timer(now);
        }
        if server
            .next_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            server.on_timer(now);
        }
        let mut progress = false;
        for _ in 0..32 {
            progress |= deliver(
                &mut client,
                &mut server,
                now,
                &mut identification,
                &mut checksum_errors,
                &mut segments,
            );
            progress |= deliver(
                &mut server,
                &mut client,
                now,
                &mut identification,
                &mut checksum_errors,
                &mut segments,
            );
        }
        if client.state() == State::Established && server.state() == State::Established {
            break;
        }
        if client.state() == State::Closed || server.state() == State::Closed {
            crate::kprintln!("QTEST: tcp loopback FAILED reason=handshake");
            crate::cpu::halt_loop();
        }
        now = now.saturating_add(if progress { 1 } else { 1_000 });
    }
    if client.state() != State::Established {
        crate::kprintln!("QTEST: tcp loopback FAILED reason=handshake_timeout");
        crate::cpu::halt_loop();
    }

    let mut sent = 0u64;
    let mut received = 0u64;
    let mut fnv = 0xCBF2_9CE4_8422_2325u64;
    let mut tx = [0u8; 8192];
    let mut rx = [0u8; 8192];
    let transfer_start = crate::cpu::rdtsc();
    while received < TOTAL {
        if client
            .next_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            client.on_timer(now);
        }
        if server
            .next_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            server.on_timer(now);
        }
        for _ in 0..64 {
            let mut progress = false;
            progress |= deliver(
                &mut client,
                &mut server,
                now,
                &mut identification,
                &mut checksum_errors,
                &mut segments,
            );
            progress |= deliver(
                &mut server,
                &mut client,
                now,
                &mut identification,
                &mut checksum_errors,
                &mut segments,
            );
            if !progress {
                break;
            }
        }
        if sent < TOTAL {
            for (offset, byte) in tx.iter_mut().enumerate() {
                *byte = tcp_pattern(sent + offset as u64);
            }
            let room = (TOTAL - sent).min(tx.len() as u64) as usize;
            sent += client.send(&tx[..room]) as u64;
        }
        let count = server.recv(&mut rx);
        for byte in &rx[..count] {
            if *byte != tcp_pattern(received) {
                crate::kprintln!("QTEST: tcp loopback FAILED reason=byte offset={}", received);
                crate::cpu::halt_loop();
            }
            fnv ^= u64::from(*byte);
            fnv = fnv.wrapping_mul(0x100_0000_01B3);
            received += 1;
        }
        now = now.saturating_add(1_000);
        if now > 30_000_000 {
            crate::kprintln!(
                "QTEST: tcp loopback FAILED reason=timeout sent={} received={}",
                sent,
                received
            );
            crate::cpu::halt_loop();
        }
    }

    // Graceful close, including TIME-WAIT expiry.
    let _ = client.close();
    for _ in 0..50_000 {
        if client
            .next_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            client.on_timer(now);
        }
        if server
            .next_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            server.on_timer(now);
        }
        for _ in 0..32 {
            let mut progress = false;
            progress |= deliver(
                &mut client,
                &mut server,
                now,
                &mut identification,
                &mut checksum_errors,
                &mut segments,
            );
            progress |= deliver(
                &mut server,
                &mut client,
                now,
                &mut identification,
                &mut checksum_errors,
                &mut segments,
            );
            if !progress {
                break;
            }
        }
        if server.is_eof() && server.recv_pending() == 0 && server.state() == State::CloseWait {
            let _ = server.close();
        }
        if client.state() == State::Closed && server.state() == State::Closed {
            break;
        }
        now = now.saturating_add(1_000);
    }

    let client_stats = client.stats();
    let transfer_cycles = crate::cpu::rdtsc().wrapping_sub(transfer_start).max(1);
    let hz = timer::tsc_hz().max(1);
    // bytes per second, then mebibytes per second.
    let mbps = (received as u128).saturating_mul(u128::from(hz))
        / u128::from(transfer_cycles)
        / (1024 * 1024);
    crate::kprintln!(
        "BENCH: tcp_loopback_mbps={} bytes={} cycles={}",
        mbps,
        received,
        transfer_cycles
    );
    crate::kprintln!(
        "QTEST: tcp loopback ok bytes={} fnv={:#018x} checksums={} retransmits={} segments={} states={:?}/{:?}",
        received,
        fnv,
        checksum_errors,
        client_stats.retransmits,
        segments,
        client.state(),
        server.state()
    );
    if checksum_errors != 0 || received != TOTAL {
        crate::kprintln!("QTEST: tcp loopback FAILED reason=checksum");
        crate::cpu::halt_loop();
    }
    crate::kprintln!("QTEST: boot ok");
    crate::cpu::isa_debug_exit(crate::cpu::QTEST_NET_TCP);
}

#[cfg(feature = "qtest-net-tcp")]
/// The byte pattern used by the loopback gate.
fn tcp_pattern(index: u64) -> u8 {
    (index.wrapping_mul(31).wrapping_add(7) & 0xFF) as u8
}
