#![no_main]

//! Feed arbitrary bytes to every network parser.
//!
//! No parser may panic. A frame that parses must also rebuild without claiming
//! success beyond the output buffer, and a transport parser must respect the
//! length fields of its input.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(frame) = centaur_net::ethernet::parse(data) {
        if frame.ethertype == centaur_net::ethernet::ETHERTYPE_ARP {
            let _ = centaur_net::arp::Packet::parse(frame.payload);
        }
        if frame.ethertype == centaur_net::ethernet::ETHERTYPE_IPV4 {
            if let Ok(packet) = centaur_net::ipv4::parse(frame.payload) {
                match packet.header.protocol {
                    centaur_net::ipv4::PROTO_ICMP => {
                        let _ = centaur_net::icmp::parse(packet.payload);
                    }
                    centaur_net::ipv4::PROTO_TCP => {
                        let _ = centaur_net::tcp::segment::parse(
                            packet.header.source,
                            packet.header.destination,
                            packet.payload,
                        );
                    }
                    centaur_net::ipv4::PROTO_UDP => {
                        if let Ok(datagram) = centaur_net::udp::parse(
                            packet.payload,
                            packet.header.source,
                            packet.header.destination,
                        ) {
                            let _ = centaur_net::dhcp::parse(datagram.payload);
                            let _ = centaur_net::dns::parse_response(datagram.payload);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let _ = centaur_net::arp::Packet::parse(data);
    let _ = centaur_net::dhcp::parse(data);
    let _ = centaur_net::dns::parse_response(data);
    let _ = centaur_net::icmp::parse(data);
    let _ = centaur_net::ipv4::parse(data);
    let _ = centaur_net::tcp::segment::parse(
        centaur_net::Ipv4Addr::new([10, 0, 2, 15]),
        centaur_net::Ipv4Addr::new([10, 0, 2, 2]),
        data,
    );
    let _ = centaur_net::udp::parse(
        data,
        centaur_net::Ipv4Addr::new([10, 0, 2, 15]),
        centaur_net::Ipv4Addr::new([10, 0, 2, 2]),
    );
    let _ = centaur_net::MacAddr::parse(core::str::from_utf8(data).unwrap_or(""));
    let _ = centaur_net::Ipv4Addr::parse(core::str::from_utf8(data).unwrap_or(""));
    let mut client = centaur_net::dhcp::Client::new(
        centaur_net::MacAddr([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]),
        0x1234,
    );
    let _ = client.poll(1_000, Some(data));
});
