//! Network tools: `ifconfig`, `ping`, `fetch`, `ncat`, and `chttpd`.
//!
//! Every tool receives its `Net` capability from `CENTAUR_NET`; a socket is a
//! separate capability created from it. The tools never talk to a device
//! directly.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use centaur_net::Ipv4Addr;
use centaurlib::net::{Net, TcpSocket};
use centaurlib::{println, sys};

use crate::util;

fn net() -> Net {
    match centaurlib::net::inherited() {
        Some(net) => net,
        None => util::fail("no network capability (CENTAUR_NET)"),
    }
}

fn parse_ip(text: &str) -> Option<Ipv4Addr> {
    Ipv4Addr::parse(text)
}

fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

/// Print interface configuration and counters.
pub mod ifconfig {
    use super::*;

    /// Entry point.
    pub fn main() {
        let net = net();
        let info = match net.info() {
            Ok(info) => info,
            Err(error) => util::fail(&format!("net_info: {error}")),
        };
        let ip = Ipv4Addr::new(info.ip);
        let gateway = Ipv4Addr::new(info.gateway);
        let dns = Ipv4Addr::new(info.dns);
        println!("eth0: flags=UP mtu {}", info.mtu);
        println!("        mac {}", format_mac(info.mac));
        println!("        inet {}/{}", ip, info.prefix);
        println!("        gateway {}", gateway);
        println!("        dns {}", dns);
        println!(
            "        rx {} tx {} arp {} dns-cache {} fragments-dropped {}",
            info.rx_frames,
            info.tx_frames,
            info.arp_entries,
            info.dns_entries,
            info.fragments_dropped
        );
        crate::qtest!(
            "QTEST: ifconfig ok mac={} ip={} gateway={}",
            format_mac(info.mac),
            ip,
            gateway
        );
    }
}

/// Send ICMP echoes.
pub mod ping {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        let mut count = 4u32;
        let mut index = 1;
        if argv.get(index).map(String::as_str) == Some("-c") {
            count = argv
                .get(index + 1)
                .and_then(|value| value.parse().ok())
                .unwrap_or(4);
            index += 2;
        }
        let Some(host) = argv.get(index) else {
            util::fail("usage: ping [-c COUNT] HOST");
        };
        let net = net();
        let address = match parse_ip(host) {
            Some(address) => address,
            None => match net.resolve(host) {
                Ok(address) => address,
                Err(error) => util::fail(&format!("cannot resolve {host}: {error}")),
            },
        };
        println!("PING {} 56 data bytes", address);
        let mut received = 0;
        for sequence in 1..=count {
            match net.ping(address, 3_000) {
                Ok(rtt) => {
                    received += 1;
                    println!(
                        "64 bytes from {}: seq={} time={}.{} ms",
                        address,
                        sequence,
                        rtt / 1000,
                        rtt % 1000
                    );
                }
                Err(error) => println!("request seq={sequence} failed: {error}"),
            }
        }
        println!(
            "--- {} ping statistics ---\n{} packets transmitted, {} received",
            address, count, received
        );
        if received > 0 {
            crate::qtest!("QTEST: ping ok sent={count} received={received} ip={address}");
        } else {
            util::fail("all pings failed");
        }
    }
}

/// Fetch an HTTP/1.1 resource.
pub mod fetch {
    use super::*;

    struct Url {
        host: String,
        port: u16,
        path: String,
    }

    fn parse_url(text: &str) -> Option<Url> {
        let rest = text.strip_prefix("http://")?;
        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, "/"),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, port.parse().ok()?),
            None => (authority, 80),
        };
        if host.is_empty() {
            return None;
        }
        Some(Url {
            host: host.to_string(),
            port,
            path: path.to_string(),
        })
    }

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        let Some(url) = argv.get(1).and_then(|text| parse_url(text)) else {
            util::fail("usage: fetch http://HOST[:PORT]/PATH");
        };
        let net = net();
        let address = match parse_ip(&url.host) {
            Some(address) => address,
            None => match net.resolve(&url.host) {
                Ok(address) => address,
                Err(error) if error == centaurlib::Error::ECAPDENIED => util::fail(&format!(
                    "permission denied by policy: net.remote {}",
                    url.host
                )),
                Err(error) => util::fail(&format!("cannot resolve {}: {error}", url.host)),
            },
        };
        let socket = match net.connect(address, url.port) {
            Ok(socket) => socket,
            Err(error) if error == centaurlib::Error::ECAPDENIED => util::fail(&format!(
                "permission denied by policy: net.remote {}:{}",
                url.host, url.port
            )),
            Err(error) => util::fail(&format!("connect: {error}")),
        };
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: centaur-fetch\r\nConnection: close\r\n\r\n",
            url.path, url.host
        );
        if let Err(error) = socket.send_all(request.as_bytes()) {
            util::fail(&format!("send: {error}"));
        }
        let response = match socket.read_to_end(1024 * 1024) {
            Ok(response) => response,
            Err(error) => util::fail(&format!("recv: {error}")),
        };
        let _ = socket.close();
        let split = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|index| index + 4)
            .unwrap_or(0);
        let head = core::str::from_utf8(&response[..split]).unwrap_or("");
        let body = &response[split..];
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("000");
        util::out_bytes(body);
        if !body.ends_with(b"\n") {
            println!();
        }
        let _ = status;
        crate::qtest!(
            "QTEST: fetch ok status={} bytes={} host={} port={}",
            status,
            body.len(),
            url.host,
            url.port
        );
    }
}

/// A minimal netcat.
pub mod ncat {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        if argv.get(1).map(String::as_str) == Some("-l") {
            listen(&argv);
        } else {
            connect(&argv);
        }
    }

    fn listen(argv: &[String]) {
        let Some(port) = argv.get(2).and_then(|value| value.parse::<u16>().ok()) else {
            util::fail("usage: ncat -l PORT");
        };
        let listener = match net().listener(port) {
            Ok(listener) => listener,
            Err(error) if error == centaurlib::Error::ECAPDENIED => {
                util::fail(&format!("permission denied by policy: net.listen {port}"))
            }
            Err(error) => util::fail(&format!("bind {port}: {error}")),
        };
        println!("ncat: listening on 0.0.0.0:{port}");
        let socket = match listener.accept() {
            Ok(socket) => socket,
            Err(error) => util::fail(&format!("accept: {error}")),
        };
        relay(socket);
    }

    fn connect(argv: &[String]) {
        let Some(host) = argv.get(1) else {
            util::fail("usage: ncat HOST PORT [MESSAGE]");
        };
        let Some(port) = argv.get(2).and_then(|value| value.parse::<u16>().ok()) else {
            util::fail("usage: ncat HOST PORT [MESSAGE]");
        };
        let net = net();
        let address = match parse_ip(host) {
            Some(address) => address,
            None => match net.resolve(host) {
                Ok(address) => address,
                Err(error) if error == centaurlib::Error::ECAPDENIED => {
                    util::fail(&format!("permission denied by policy: net.remote {host}"))
                }
                Err(error) => util::fail(&format!("cannot resolve {host}: {error}")),
            },
        };
        let socket = match net.connect(address, port) {
            Ok(socket) => socket,
            Err(error) if error == centaurlib::Error::ECAPDENIED => util::fail(&format!(
                "permission denied by policy: net.remote {host}:{port}"
            )),
            Err(error) => util::fail(&format!("connect: {error}")),
        };
        if let Some(message) = argv.get(3) {
            if let Err(error) = socket.send_all(message.as_bytes()) {
                util::fail(&format!("send: {error}"));
            }
        }
        relay(socket);
    }

    fn relay(socket: TcpSocket) {
        let mut buffer = [0u8; 4096];
        loop {
            match socket.recv(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    util::out_bytes(&buffer[..count]);
                    let _ = socket.send(&buffer[..count]);
                }
                Err(error) => {
                    println!("ncat: {error}");
                    break;
                }
            }
        }
        let _ = socket.close();
    }
}

/// A tiny HTTP server with live system information.
pub mod chttpd {
    use super::*;

    fn escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    fn page() -> String {
        let uptime = sys::uptime_ns().max(0) as u64 / 1_000_000_000;
        let processes = sys::process_count().max(0);
        let memory = sys::memory_info();
        let mut version = [0u8; 64];
        let version_len = sys::version(&mut version).max(0) as usize;
        let version =
            core::str::from_utf8(&version[..version_len.min(version.len())]).unwrap_or("CentaurOS");
        let memory_line = match memory {
            Some(memory) => format!(
                "{} MiB usable, {} MiB free",
                memory.total_bytes / (1024 * 1024),
                memory.free_bytes / (1024 * 1024)
            ),
            None => String::from("unavailable"),
        };
        format!(
            "<!doctype html><html><head><title>CentaurOS</title></head>\
<body><h1>CentaurOS / Chiron</h1>\
<p>Version: {}</p>\
<p>Uptime: {} s</p>\
<p>Processes: {}</p>\
<p>Memory: {}</p>\
<p>Served by chttpd over a TCP socket capability.</p></body></html>\n",
            escape(version),
            uptime,
            processes,
            escape(&memory_line)
        )
    }

    /// Entry point.
    pub fn main() {
        let port = centaurlib::args::env("CENTAUR_HTTP_PORT")
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(80);
        let listener = match net().listener(port) {
            Ok(listener) => listener,
            Err(error) if error == centaurlib::Error::ECAPDENIED => {
                util::fail(&format!("permission denied by policy: net.listen {port}"))
            }
            Err(error) => util::fail(&format!("bind {port}: {error}")),
        };
        crate::qtest!("QTEST: chttpd ready port={port}");
        loop {
            let socket = match listener.accept() {
                Ok(socket) => socket,
                Err(error) => {
                    println!("chttpd: accept: {error}");
                    continue;
                }
            };
            serve(socket);
        }
    }

    fn serve(socket: TcpSocket) {
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        while request.len() < 8192 {
            match socket.recv(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    request.extend_from_slice(&buffer[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let body = page();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = socket.send_all(response.as_bytes());
        let _ = socket.close();
    }
}
