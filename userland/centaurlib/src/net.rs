//! Networking capabilities and blocking/async TCP sockets.
//!
//! A [`Net`] wraps a `Net` capability. Sockets are separate capabilities, so
//! they can be duplicated or transferred independently of the namespace.
//!
//! The socket operations block in the kernel. The `async` methods are awaitable
//! and compose with the runtime, but v1 executes the underlying syscall inline;
//! a real non-blocking reactor arrives with a future ABI revision.

use alloc::vec::Vec;

use centaur_net::Ipv4Addr;

use crate::error::{check, Error, Result};
use crate::sys;

/// A network capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Net {
    handle: u64,
}

impl Net {
    /// Acquire the namespace capability (PID 1 only).
    pub fn acquire() -> Result<Self> {
        let handle = check(sys::net_acquire())? as u64;
        Ok(Self { handle })
    }

    /// Wrap an existing handle received through an environment variable or a
    /// capability transfer.
    pub const fn from_handle(handle: u64) -> Self {
        Self { handle }
    }

    /// The raw capability handle.
    pub const fn handle(self) -> u64 {
        self.handle
    }

    /// Read the interface configuration and counters.
    pub fn info(self) -> Result<centaur_abi::NetInfo> {
        let mut info = centaur_abi::NetInfo::default();
        check(sys::net_info(self.handle, &mut info))?;
        Ok(info)
    }

    /// Return the MAC address as `aa:bb:cc:dd:ee:ff`.
    pub fn mac(self) -> Result<[u8; 6]> {
        Ok(self.info()?.mac)
    }

    /// Resolve a name.
    pub fn resolve(self, name: &str) -> Result<Ipv4Addr> {
        let address = check(sys::net_resolve(self.handle, name))? as u32;
        Ok(Ipv4Addr::from_u32(address))
    }

    /// Ping an address; returns the round-trip time in microseconds.
    pub fn ping(self, address: Ipv4Addr, timeout_ms: u64) -> Result<u32> {
        let rtt = check(sys::net_ping(self.handle, address.to_u32(), timeout_ms))?;
        Ok(rtt as u32)
    }

    /// Create a TCP client socket.
    pub fn tcp(self) -> Result<TcpSocket> {
        let handle = check(sys::socket_create(
            self.handle,
            centaur_abi::SOCKET_KIND_TCP,
        ))? as u64;
        Ok(TcpSocket { handle, net: self })
    }

    /// Create a TCP socket bound to `port` and put it into `LISTEN`.
    pub fn listener(self, port: u16) -> Result<TcpListener> {
        let socket = self.tcp()?;
        let port = check(sys::socket_bind(socket.handle, port))? as u16;
        check(sys::socket_listen(socket.handle))?;
        Ok(TcpListener { socket, port })
    }

    /// Create a TCP socket, connect it, and return a stream.
    pub fn connect(self, address: Ipv4Addr, port: u16) -> Result<TcpSocket> {
        let socket = self.tcp()?;
        check(sys::socket_connect(socket.handle, address.to_u32(), port))?;
        Ok(socket)
    }
}

/// A connected TCP socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TcpSocket {
    handle: u64,
    net: Net,
}

impl TcpSocket {
    /// The raw socket handle.
    pub const fn handle(self) -> u64 {
        self.handle
    }

    /// The owning network capability.
    pub const fn net(self) -> Net {
        self.net
    }

    /// Send bytes, returning the accepted count.
    pub fn send(self, bytes: &[u8]) -> Result<usize> {
        let count = check(sys::socket_send(self.handle, bytes))?;
        Ok(count as usize)
    }

    /// Send every byte.
    pub fn send_all(self, bytes: &[u8]) -> Result<()> {
        let mut sent = 0;
        while sent < bytes.len() {
            let count = self.send(&bytes[sent..])?;
            if count == 0 {
                return Err(Error::EPIPE);
            }
            sent += count;
        }
        Ok(())
    }

    /// Receive bytes; zero means EOF.
    pub fn recv(self, out: &mut [u8]) -> Result<usize> {
        let count = check(sys::socket_recv(self.handle, out))?;
        Ok(count as usize)
    }

    /// Read until EOF or `limit` bytes.
    pub fn read_to_end(self, limit: usize) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        let mut buffer = [0u8; 4096];
        while data.len() < limit {
            let capacity = (limit - data.len()).min(buffer.len());
            let count = self.recv(&mut buffer[..capacity])?;
            if count == 0 {
                break;
            }
            data.extend_from_slice(&buffer[..count]);
        }
        Ok(data)
    }

    /// Shut the connection down gracefully.
    pub fn close(self) -> Result<()> {
        check(sys::socket_close(self.handle))?;
        Ok(())
    }

    /// Awaitable connect helper.
    pub async fn connect_async(net: Net, address: Ipv4Addr, port: u16) -> Result<Self> {
        net.connect(address, port)
    }

    /// Awaitable send helper.
    pub async fn send_async(self, bytes: &[u8]) -> Result<usize> {
        self.send(bytes)
    }

    /// Awaitable receive helper.
    pub async fn recv_async(self, out: &mut [u8]) -> Result<usize> {
        self.recv(out)
    }
}

/// A listening TCP socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TcpListener {
    socket: TcpSocket,
    port: u16,
}

impl TcpListener {
    /// The bound port.
    pub const fn port(self) -> u16 {
        self.port
    }

    /// The raw handle.
    pub const fn handle(self) -> u64 {
        self.socket.handle
    }

    /// Accept one connection.
    pub fn accept(self) -> Result<TcpSocket> {
        let handle = check(sys::socket_accept(self.socket.handle))? as u64;
        Ok(TcpSocket {
            handle,
            net: self.socket.net,
        })
    }

    /// Awaitable accept helper.
    pub async fn accept_async(self) -> Result<TcpSocket> {
        self.accept()
    }
}

/// Read the net handle that a parent passed in `CENTAUR_NET`.
pub fn inherited() -> Option<Net> {
    crate::args::env_u64("CENTAUR_NET").map(Net::from_handle)
}
