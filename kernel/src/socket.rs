//! Socket capabilities and the TCP service thread.
//!
//! A `Net` capability is the right to create sockets. Each socket is its own
//! capability object holding a `tcp::Socket`; the service thread is the only
//! caller of the device receive path once it starts, so application threads
//! only mutate socket state under a mutex and wake the service.
//!
//! Lock order is table -> socket. The socket lock is never held across a
//! transmit, a wait, or a log.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_abi::{
    Error, RIGHT_ACCEPT, RIGHT_BIND, RIGHT_CONNECT, RIGHT_LISTEN, RIGHT_RECV, RIGHT_SEND,
};
use centaur_cap::{Handle, Rights};
use centaur_log::{info, warn};
use centaur_net::policy::NetRule;
use centaur_net::tcp::{self, Config, Endpoint, Socket, State};
use centaur_net::Ipv4Addr;

use crate::kobject::KernelObject;
use crate::mm::usercopy;
use crate::process::Process;
use crate::sync::{Mutex, WaitQueue};
use crate::{net, timer};

/// Maximum concurrent sockets.
pub const MAX_SOCKETS: usize = 32;
/// Default receive/send capacity per direction.
const CAPACITY: u32 = 64 * 1024;
/// Listen backlog is one connection: a new passive socket replaces the listener
/// after every accept. Documented in the networking chapter.
const WAIT_SLICE_MS: u64 = 5;
/// Connect timeout.
const CONNECT_TIMEOUT_MS: u64 = 5_000;

/// A `Net` capability: the right to create sockets plus an optional scope.
///
/// `any` is the legacy/PID-1 scope: no remote or listen restriction. A scoped
/// capability carries an explicit remote allowlist and listen-port allowlist;
/// every socket created from it inherits the scope, so attenuation cannot be
/// undone by accepting a connection.
pub struct NetCap {
    remote: Vec<NetRule>,
    listen: Vec<u16>,
    any: bool,
}

impl NetCap {
    /// Create a network capability with the given scope.
    pub fn new(remote: Vec<NetRule>, listen: Vec<u16>, any: bool) -> Self {
        Self {
            remote,
            listen,
            any,
        }
    }

    /// Whether a connection to `address:port` is allowed.
    pub fn allows_connect(&self, address: Ipv4Addr, port: u16) -> bool {
        self.any || self.remote.iter().any(|rule| rule.allows(address, port))
    }

    /// Whether binding or listening on `port` is allowed.
    pub fn allows_listen(&self, port: u16) -> bool {
        self.any || self.listen.contains(&port)
    }

    /// Whether an ICMP echo to `address` is allowed by any remote rule.
    pub fn allows_ping(&self, address: Ipv4Addr) -> bool {
        self.any || self.remote.iter().any(|rule| rule.cidr.contains(address))
    }
}

/// One socket capability.
pub struct SocketEntry {
    core: Mutex<Socket>,
    waiters: WaitQueue,
    /// Ring operations waiting for this socket to change state.
    ops: crate::opwait::OpWaiters,
    progress: AtomicU64,
    scope: Arc<NetCap>,
    /// Set once a non-blocking connect has started, so a reset is reported as
    /// `ECONNREFUSED` instead of restarting the handshake.
    connect_started: core::sync::atomic::AtomicBool,
}

impl SocketEntry {
    fn new(core: Socket, scope: Arc<NetCap>) -> Arc<Self> {
        Arc::new(Self {
            core: Mutex::new(core),
            waiters: WaitQueue::new(),
            ops: crate::opwait::OpWaiters::new(),
            progress: AtomicU64::new(0),
            scope,
            connect_started: core::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The local port.
    pub fn port(&self) -> u16 {
        self.core.lock().local().port
    }

    fn config() -> Config {
        Config {
            mss: 1460,
            rcv_cap: CAPACITY,
            snd_cap: CAPACITY,
            nagle: true,
            ..Config::default()
        }
    }

    fn wake(&self) {
        self.progress.fetch_add(1, Ordering::Release);
        self.waiters.wake_all();
        self.ops.wake_all();
    }

    /// Ring operations waiting for this socket.
    pub fn ops(&self) -> &crate::opwait::OpWaiters {
        &self.ops
    }

    fn wait_slice(&self) {
        let deadline = timer::ticks().saturating_add(WAIT_SLICE_MS);
        let _ = self.waiters.wait_timeout(deadline);
    }
}

static SOCKETS: Mutex<Vec<Arc<SocketEntry>>> = Mutex::new(Vec::new());
static SERVICE_STARTED: AtomicBool = AtomicBool::new(false);

/// Snapshot the live socket table.
fn snapshot() -> Vec<Arc<SocketEntry>> {
    SOCKETS.lock().clone()
}

fn insert(entry: Arc<SocketEntry>) -> bool {
    let mut table = SOCKETS.lock();
    if table.len() >= MAX_SOCKETS {
        return false;
    }
    table.push(entry);
    true
}

fn local_ip() -> Ipv4Addr {
    net::interface()
        .map(|interface| interface.ip)
        .filter(|ip| !ip.is_unspecified())
        .unwrap_or(Ipv4Addr::UNSPECIFIED)
}

fn allocate_port() -> Option<u16> {
    let table = SOCKETS.lock();
    let mut candidate = 49_152u16;
    loop {
        if !table
            .iter()
            .any(|entry| entry.core.lock().local().port == candidate)
        {
            return Some(candidate);
        }
        candidate = if candidate == u16::MAX {
            49_152
        } else {
            candidate + 1
        };
    }
}

fn random_iss() -> tcp::seq::Seq {
    let mut bytes = [0u8; 4];
    if !crate::rand::fill_bytes(&mut bytes) {
        bytes = (timer::now_ns() as u32).to_le_bytes();
    }
    tcp::seq::Seq(u32::from_le_bytes(bytes))
}

/// Create an unbound TCP socket scoped by `net`.
pub fn create(net: Arc<NetCap>) -> Option<Arc<SocketEntry>> {
    let port = allocate_port()?;
    let socket = Socket::new_unbound(
        SocketEntry::config(),
        Endpoint::new(local_ip(), port),
        random_iss(),
    );
    let entry = SocketEntry::new(socket, net);
    if !insert(Arc::clone(&entry)) {
        return None;
    }
    Some(entry)
}

/// Start the network service thread once.
pub fn start_service() {
    if SERVICE_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    match crate::sched::spawn_kernel("net", service) {
        Some(id) => info!(target: "net", "service thread started id={id}"),
        None => warn!(target: "net", "cannot spawn the service thread"),
    }
}

extern "C" fn service() -> ! {
    loop {
        net::poll_wait(1);
        service_once();
        net::age_caches();
    }
}

/// One service pass: timers, one segment per socket, and transmits.
pub fn service_once() {
    let now = net::now_us();
    let entries = snapshot();
    for entry in &entries {
        let mut segment = [0u8; 1500];
        let mut outgoing = None;
        {
            let mut core = entry.core.lock();
            if core.next_deadline().is_some_and(|deadline| deadline <= now) {
                core.on_timer(now);
            }
            if let Some(length) = core.poll_transmit(now, &mut segment) {
                outgoing = Some((core.remote(), length));
            }
        }
        if let Some((remote, length)) = outgoing {
            let _ = net::send_ipv4(
                remote.address,
                centaur_net::ipv4::PROTO_TCP,
                &segment[..length],
                None,
            );
            entry.wake();
        }
    }
    // Reap entries that have fully closed; the capability keeps the object
    // alive for a user that still holds the handle, but it needs no service.
    let closed: Vec<Arc<SocketEntry>> = snapshot()
        .into_iter()
        .filter(|entry| entry.core.lock().state() == State::Closed)
        .collect();
    if !closed.is_empty() {
        SOCKETS
            .lock()
            .retain(|entry| !closed.iter().any(|closed| Arc::ptr_eq(entry, closed)));
    }
}

/// Feed one received TCP segment to the best matching socket.
pub fn handle_tcp(packet: &centaur_net::ipv4::Packet<'_>) {
    let Ok(segment) = tcp::segment::parse(
        packet.header.source,
        packet.header.destination,
        packet.payload,
    ) else {
        return;
    };
    let entries = snapshot();
    // Prefer an established connection over a listener on the same port.
    for entry in &entries {
        let mut core = entry.core.lock();
        if core.state() != State::Listen
            && core.local().port == segment.dst_port
            && core.remote().address == packet.header.source
            && core.remote().port == segment.src_port
        {
            let _ = core.input(net::now_us(), packet.header.source, segment);
            drop(core);
            entry.wake();
            return;
        }
    }
    for entry in &entries {
        let mut core = entry.core.lock();
        if core.state() == State::Listen && core.local().port == segment.dst_port {
            let _ = core.input(net::now_us(), packet.header.source, segment);
            drop(core);
            entry.wake();
            return;
        }
    }
}

/// One non-blocking step of connecting a socket to `remote`.
///
/// Returns `Ok(true)` once the connection is established and `Ok(false)` while
/// the handshake is still in flight. The first call starts the handshake.
pub fn try_connect(entry: &Arc<SocketEntry>, remote: Endpoint) -> Result<bool, Error> {
    if !entry.scope.allows_connect(remote.address, remote.port) {
        return Err(Error::Ecapdenied);
    }
    start_service();
    let mut core = entry.core.lock();
    match core.state() {
        State::Established => return Ok(true),
        State::Listen => return Err(Error::Einval),
        State::Closed => {
            if entry.connect_started.swap(true, Ordering::AcqRel) {
                return Err(Error::Econnrefused);
            }
        }
        _ => return Ok(false),
    }
    let local = Endpoint::new(local_ip(), entry.port());
    *core = Socket::new_active(
        SocketEntry::config(),
        local,
        remote,
        random_iss(),
        net::now_us(),
    );
    Ok(false)
}

/// Make a socket a TCP client connected to `remote`.
pub fn connect(entry: &Arc<SocketEntry>, remote: Endpoint) -> Result<(), Error> {
    let deadline = timer::ticks().saturating_add(CONNECT_TIMEOUT_MS);
    loop {
        if try_connect(entry, remote)? {
            return Ok(());
        }
        if timer::ticks() >= deadline {
            entry.core.lock().abort();
            return Err(Error::Etimeout);
        }
        entry.wait_slice();
    }
}

/// Bind to `port` (zero keeps the allocated ephemeral port).
pub fn bind(entry: &Arc<SocketEntry>, port: u16) -> Result<u16, Error> {
    let port = if port == 0 { entry.port() } else { port };
    if !entry.scope.allows_listen(port) {
        return Err(Error::Ecapdenied);
    }
    let table = snapshot();
    if table
        .iter()
        .any(|candidate| candidate.port() == port && !Arc::ptr_eq(candidate, entry))
    {
        return Err(Error::Eaddrinuse);
    }
    let socket = Socket::new_passive(
        SocketEntry::config(),
        Endpoint::new(local_ip(), port),
        random_iss(),
    );
    *entry.core.lock() = socket;
    Ok(port)
}

/// Put the socket into `LISTEN`.
pub fn listen(entry: &Arc<SocketEntry>) -> Result<(), Error> {
    let mut core = entry.core.lock();
    match core.state() {
        State::Listen => Ok(()),
        State::Closed => {
            *core = Socket::new_passive(
                SocketEntry::config(),
                Endpoint::new(local_ip(), entry.port()),
                random_iss(),
            );
            Ok(())
        }
        _ => Err(Error::Einval),
    }
}

/// One non-blocking step of accepting a connection.
pub fn try_accept(entry: &Arc<SocketEntry>) -> Result<Option<Arc<SocketEntry>>, Error> {
    start_service();
    let core = entry.core.lock();
    let state = core.state();
    if state == State::Listen {
        return Ok(None);
    }
    if state == State::Closed {
        drop(core);
        *entry.core.lock() = Socket::new_passive(
            SocketEntry::config(),
            Endpoint::new(local_ip(), entry.port()),
            random_iss(),
        );
        return Ok(None);
    }
    if !(state.is_synchronized() || state == State::CloseWait) {
        return Ok(None);
    }
    drop(core);
    let mut core = entry.core.lock();
    let connected = core::mem::replace(
        &mut *core,
        Socket::new_passive(
            SocketEntry::config(),
            Endpoint::new(local_ip(), entry.port()),
            random_iss(),
        ),
    );
    let child = SocketEntry::new(connected, Arc::clone(&entry.scope));
    // Insert while the listener lock is held so the service thread cannot route
    // the host's first data segment to the fresh passive socket and answer it
    // with RST.
    if !insert(Arc::clone(&child)) {
        drop(core);
        return Err(Error::Enfile);
    }
    drop(core);
    entry.wake();
    Ok(Some(child))
}

/// Wait for a connection and return a new connected socket.
pub fn accept(entry: &Arc<SocketEntry>) -> Result<Arc<SocketEntry>, Error> {
    loop {
        if let Some(child) = try_accept(entry)? {
            return Ok(child);
        }
        entry.wait_slice();
    }
}

/// One non-blocking step of sending bytes.
pub fn try_send(entry: &Arc<SocketEntry>, bytes: &[u8]) -> Result<Option<usize>, Error> {
    let mut core = entry.core.lock();
    match core.error() {
        Some(centaur_net::NetError::Reset) => return Err(Error::Econnreset),
        Some(_) => return Err(Error::Eio),
        None => {}
    }
    if matches!(core.state(), State::Closed | State::Listen) {
        return Err(Error::Enotconn);
    }
    let accepted = core.send(bytes);
    drop(core);
    if accepted > 0 {
        entry.wake();
        Ok(Some(accepted))
    } else {
        Ok(None)
    }
}

/// Queue outgoing bytes, blocking while the send buffer is full.
pub fn send(entry: &Arc<SocketEntry>, bytes: &[u8]) -> Result<usize, Error> {
    let deadline = timer::ticks().saturating_add(30_000);
    loop {
        if let Some(count) = try_send(entry, bytes)? {
            return Ok(count);
        }
        if timer::ticks() >= deadline {
            return Err(Error::Etimeout);
        }
        entry.wait_slice();
    }
}

/// One non-blocking step of receiving bytes.
pub fn try_recv(entry: &Arc<SocketEntry>, out: &mut [u8]) -> Result<Option<usize>, Error> {
    let mut core = entry.core.lock();
    match core.error() {
        Some(centaur_net::NetError::Reset) => return Err(Error::Econnreset),
        Some(_) => return Err(Error::Eio),
        None => {}
    }
    let count = core.recv(out);
    if count > 0 {
        drop(core);
        entry.wake();
        return Ok(Some(count));
    }
    if core.is_eof() && core.recv_pending() == 0 {
        return Ok(Some(0));
    }
    Ok(None)
}

/// Read received bytes, blocking until data or EOF.
pub fn recv(entry: &Arc<SocketEntry>, out: &mut [u8]) -> Result<usize, Error> {
    let deadline = timer::ticks().saturating_add(30_000);
    loop {
        if let Some(count) = try_recv(entry, out)? {
            return Ok(count);
        }
        if timer::ticks() >= deadline {
            return Err(Error::Etimeout);
        }
        entry.wait_slice();
    }
}

/// Close a socket and let the service finish the handshake.
pub fn close(entry: &Arc<SocketEntry>) -> Result<(), Error> {
    let mut core = entry.core.lock();
    let result = core.close().map_err(|_| Error::Einval);
    drop(core);
    entry.wake();
    if result.is_ok() {
        // The service removes the entry once both sides are closed.
    }
    result
}

/// Close a socket and remove it from the global table during process teardown.
pub fn shutdown_entry(entry: &Arc<SocketEntry>) {
    let _ = close(entry);
    SOCKETS
        .lock()
        .retain(|candidate| !Arc::ptr_eq(candidate, entry));
}

/// Insert a socket capability into `process`.
pub fn insert_socket(process: *mut Process, entry: Arc<SocketEntry>) -> Result<u64, Error> {
    if process.is_null() {
        return Err(Error::Eperm);
    }
    let rights = Rights::READ
        | Rights::DUP
        | Rights::WAIT
        | Rights::from_bits_retain(RIGHT_CONNECT as u32)
        | Rights::from_bits_retain(RIGHT_ACCEPT as u32)
        | Rights::from_bits_retain(RIGHT_BIND as u32)
        | Rights::from_bits_retain(RIGHT_LISTEN as u32)
        | Rights::from_bits_retain(RIGHT_SEND as u32)
        | Rights::from_bits_retain(RIGHT_RECV as u32);
    // SAFETY: the calling process owns this thread's syscall context and the
    // helper serialises the table.
    let handle =
        unsafe { crate::process::insert_handle(process, KernelObject::Socket(entry), rights)? };
    Ok(handle.to_raw())
}

/// Resolve a handle to a socket and check one right.
pub fn resolve_socket(
    process: *mut Process,
    raw: u64,
    right: u64,
) -> Result<Arc<SocketEntry>, Error> {
    if process.is_null() {
        return Err(Error::Eperm);
    }
    let handle = Handle::from_raw(raw);
    // SAFETY: the calling process owns this syscall context; the helper locks
    // the table.
    let (object, rights) = unsafe { crate::process::resolve_handle_locked(process, handle) }?;
    if !rights.contains(Rights::from_bits_retain(right as u32)) {
        return Err(Error::Ecapdenied);
    }
    match object {
        KernelObject::Socket(entry) => Ok(entry),
        _ => Err(Error::Ebadf),
    }
}

/// Resolve a handle to a net capability and check one right.
pub fn resolve_net(process: *mut Process, raw: u64, right: u64) -> Result<Arc<NetCap>, Error> {
    if process.is_null() {
        return Err(Error::Eperm);
    }
    let handle = Handle::from_raw(raw);
    // SAFETY: the calling process owns this syscall context; the helper locks
    // the table.
    let (object, rights) = unsafe { crate::process::resolve_handle_locked(process, handle) }?;
    if !rights.contains(Rights::from_bits_retain(right as u32)) {
        return Err(Error::Ecapdenied);
    }
    match object {
        KernelObject::Net(net) => Ok(net),
        _ => Err(Error::Ebadf),
    }
}

/// Copy `bytes` from a user pointer into the kernel.
pub fn copy_from_user(out: &mut [u8], address: u64) -> Result<(), Error> {
    usercopy::copy_from_user(out, address).map_err(|_| Error::Efault)
}

/// Copy `bytes` to a user pointer.
pub fn copy_to_user(address: u64, bytes: &[u8]) -> Result<(), Error> {
    usercopy::copy_to_user(address, bytes).map_err(|_| Error::Efault)
}
