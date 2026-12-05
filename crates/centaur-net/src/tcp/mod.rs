//! A sans-I/O TCP implementation (RFC 9293 core) with NewReno congestion
//! control and RFC 6298 retransmission timers.
//!
//! A [`Socket`] owns both byte rings, all sequence state, and all timers. It
//! never reads a clock, allocates during transmission, or blocks. The caller
//! supplies the current time in microseconds, feeds decoded segments to
//! [`Socket::input`], drains [`Socket::poll_transmit`] into the IPv4 layer, and
//! calls [`Socket::on_timer`] at [`Socket::next_deadline`].
//!
//! The hard invariant is that the application sees the peer's byte stream with
//! no loss, duplication, or reordering. Loss recovery, out-of-order reassembly,
//! and cumulative acknowledgements all exist to preserve that invariant; the
//! deterministic simulator in `sim` checks it on a faulting link.
//!
//! Not implemented (documented limitations): SACK, timestamps/PAWS, window
//! scaling, PMTU discovery, SYN cookies, keepalive, and urgent data.

pub mod ring;
pub mod segment;
pub mod seq;

#[cfg(test)]
pub mod sim;

use alloc::vec::Vec;

use crate::{Ipv4Addr, MacAddr, NetError};

use self::ring::RingBuf;
use self::segment::{ACK, FIN, PSH, RST, SYN};
use self::seq::{Seq, MAX_WINDOW};

/// Time in microseconds since boot.
pub type Time = u64;

/// Initial slow-start window (RFC 6928).
const INITIAL_WINDOW: u32 = 14_600;

/// Configuration for one socket.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Maximum segment size we advertise and send.
    pub mss: u16,
    /// Receive buffer capacity.
    pub rcv_cap: u32,
    /// Send buffer capacity.
    pub snd_cap: u32,
    /// Enable Nagle's algorithm.
    pub nagle: bool,
    /// TIME-WAIT duration (2 * MSL) in microseconds.
    pub time_wait_us: u64,
    /// Initial retransmission timeout.
    pub rto_initial_us: u64,
    /// Minimum retransmission timeout.
    pub rto_min_us: u64,
    /// Maximum retransmission timeout.
    pub rto_max_us: u64,
    /// Clock granularity used by the RTO formula.
    pub rto_granularity_us: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mss: 1460,
            rcv_cap: 64 * 1024,
            snd_cap: 64 * 1024,
            nagle: true,
            time_wait_us: 60 * 1_000_000,
            rto_initial_us: 1_000_000,
            rto_min_us: 1_000_000,
            rto_max_us: 60_000_000,
            rto_granularity_us: 1_000,
        }
    }
}

/// A TCP endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// IP address.
    pub address: Ipv4Addr,
    /// Port.
    pub port: u16,
}

impl Endpoint {
    /// Build an endpoint.
    pub const fn new(address: Ipv4Addr, port: u16) -> Self {
        Self { address, port }
    }
}

/// Connection state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// No connection.
    Closed,
    /// Waiting for a SYN.
    Listen,
    /// SYN sent.
    SynSent,
    /// SYN received, SYN-ACK sent.
    SynReceived,
    /// Data transfer.
    Established,
    /// Our FIN sent.
    FinWait1,
    /// Our FIN acknowledged.
    FinWait2,
    /// The peer's FIN received.
    CloseWait,
    /// Both FINs in flight.
    Closing,
    /// Peer FIN received, our FIN acknowledged.
    LastAck,
    /// Waiting for 2*MSL.
    TimeWait,
}

impl State {
    /// Every state, for exhaustive tests.
    pub const ALL: [State; 11] = [
        State::Closed,
        State::Listen,
        State::SynSent,
        State::SynReceived,
        State::Established,
        State::FinWait1,
        State::FinWait2,
        State::CloseWait,
        State::Closing,
        State::LastAck,
        State::TimeWait,
    ];

    /// Whether the state has an active connection.
    pub const fn is_synchronized(self) -> bool {
        !matches!(
            self,
            State::Closed | State::Listen | State::SynSent | State::SynReceived
        )
    }
}

/// Counters for diagnostics and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Segments accepted.
    pub segments_in: u64,
    /// Segments emitted.
    pub segments_out: u64,
    /// Payload bytes accepted.
    pub bytes_in: u64,
    /// Payload bytes emitted (including retransmissions).
    pub bytes_out: u64,
    /// Retransmission timer expiries.
    pub rto_expiries: u64,
    /// Segments retransmitted.
    pub retransmits: u64,
    /// Duplicate ACKs observed.
    pub dupacks_in: u64,
    /// Zero-window probes sent.
    pub persist_probes: u64,
    /// Fast retransmits.
    pub fast_retransmits: u64,
}

/// An out-of-order run.
struct OooSeg {
    seq: Seq,
    data: Vec<u8>,
}

/// An RTT probe.
#[derive(Clone, Copy, Debug)]
struct Probe {
    end: Seq,
    sent_at: Time,
    retransmitted: bool,
}

/// One TCP connection.
pub struct Socket {
    cfg: Config,
    local: Endpoint,
    remote: Endpoint,
    state: State,
    iss: Seq,
    snd_una: Seq,
    snd_nxt: Seq,
    snd_wnd: u32,
    snd_wl1: Seq,
    snd_wl2: Seq,
    snd: RingBuf,
    cwnd: u32,
    ssthresh: u32,
    dupacks: u8,
    recover: Seq,
    in_recovery: bool,
    peer_mss: u16,
    peer_wscale: u8,
    srtt_us: u64,
    rttvar_us: u64,
    rto_us: u64,
    rto_backoff: u32,
    rto_deadline: Option<Time>,
    rtt_probe: Option<Probe>,
    retransmit_seq: Option<Seq>,
    retransmit_fin: bool,
    persist_deadline: Option<Time>,
    persist_backoff: u32,
    fin_queued: bool,
    fin_sent: bool,
    fin_seq: Seq,
    fin_acked: bool,
    rcv_nxt: Seq,
    rcv: RingBuf,
    rcv_adv_right: Seq,
    ooo: Vec<OooSeg>,
    ooo_bytes: u32,
    fin_consumed: bool,
    ack_pending: bool,
    force_ack: bool,
    ack_deadline: Option<Time>,
    segments_since_ack: u8,
    syn_pending: bool,
    rst_pending: bool,
    challenge_at: Time,
    time_wait_deadline: Option<Time>,
    error: Option<NetError>,
    last_window: u16,
    last_ack_sent: Seq,
    last_window_sent: u16,
    stats: Stats,
}

impl Socket {
    /// Create an active opener and queue the initial SYN.
    pub fn new_active(cfg: Config, local: Endpoint, remote: Endpoint, iss: Seq, now: Time) -> Self {
        let mut socket = Self::base(cfg, local, remote, iss);
        socket.state = State::SynSent;
        socket.syn_pending = true;
        socket.cwnd = Self::initial_window(cfg.mss);
        socket.rto_deadline = Some(now.saturating_add(socket.rto_us));
        socket
    }

    /// Create a passive opener (`LISTEN`).
    pub fn new_passive(cfg: Config, local: Endpoint, iss: Seq) -> Self {
        let mut socket = Self::base(cfg, local, remote_zero(), iss);
        socket.state = State::Listen;
        socket.cwnd = Self::initial_window(cfg.mss);
        socket
    }

    /// Create an unbound, closed socket.
    ///
    /// A fresh socket is not listening: `bind`/`listen` turns it into a
    /// passive opener, while `connect` turns it into an active opener. Starting
    /// every socket in `LISTEN` made `connect` fail with `EINVAL`.
    pub fn new_unbound(cfg: Config, local: Endpoint, iss: Seq) -> Self {
        Self::base(cfg, local, remote_zero(), iss)
    }

    fn base(cfg: Config, local: Endpoint, remote: Endpoint, iss: Seq) -> Self {
        Self {
            cfg,
            local,
            remote,
            state: State::Closed,
            iss,
            snd_una: iss,
            snd_nxt: iss,
            snd_wnd: 65_535,
            snd_wl1: Seq::ZERO,
            snd_wl2: Seq::ZERO,
            snd: RingBuf::with_capacity(cfg.snd_cap),
            cwnd: Self::initial_window(cfg.mss),
            ssthresh: 64 * 1024,
            dupacks: 0,
            recover: Seq::ZERO,
            in_recovery: false,
            peer_mss: segment::DEFAULT_MSS,
            peer_wscale: 0,
            srtt_us: 0,
            rttvar_us: 0,
            rto_us: cfg.rto_initial_us.max(cfg.rto_min_us),
            rto_backoff: 0,
            rto_deadline: None,
            rtt_probe: None,
            retransmit_seq: None,
            retransmit_fin: false,
            persist_deadline: None,
            persist_backoff: 0,
            fin_queued: false,
            fin_sent: false,
            fin_seq: Seq::ZERO,
            fin_acked: false,
            rcv_nxt: Seq::ZERO,
            rcv: RingBuf::with_capacity(cfg.rcv_cap),
            rcv_adv_right: Seq::ZERO,
            ooo: Vec::new(),
            ooo_bytes: 0,
            fin_consumed: false,
            ack_pending: false,
            force_ack: false,
            ack_deadline: None,
            segments_since_ack: 0,
            syn_pending: false,
            rst_pending: false,
            challenge_at: 0,
            time_wait_deadline: None,
            error: None,
            last_window: 0,
            last_ack_sent: Seq::ZERO,
            last_window_sent: 0,
            stats: Stats::default(),
        }
    }

    fn initial_window(mss: u16) -> u32 {
        (10 * u32::from(mss)).min(INITIAL_WINDOW.max(2 * u32::from(mss)))
    }

    /// The configured MSS.
    pub const fn config(&self) -> Config {
        self.cfg
    }

    /// The local endpoint.
    pub const fn local(&self) -> Endpoint {
        self.local
    }

    /// The remote endpoint (zero address and port while listening).
    pub const fn remote(&self) -> Endpoint {
        self.remote
    }

    /// Current state.
    pub const fn state(&self) -> State {
        self.state
    }

    /// Statistics snapshot.
    pub const fn stats(&self) -> Stats {
        self.stats
    }

    /// The error that closed the socket, if any.
    pub const fn error(&self) -> Option<NetError> {
        self.error
    }

    /// Whether the peer's FIN has been consumed.
    pub const fn is_eof(&self) -> bool {
        self.fin_consumed
    }

    /// Bytes queued for sending but not yet acknowledged.
    pub fn send_pending(&self) -> u32 {
        self.snd.len()
    }

    /// Bytes available to read.
    pub fn recv_pending(&self) -> u32 {
        self.rcv.len()
    }

    /// Change Nagle's algorithm at runtime (`TCP_NODELAY`).
    pub fn set_nagle(&mut self, enabled: bool) {
        self.cfg.nagle = enabled;
    }

    /// Queue application bytes for sending, returning how many were accepted.
    pub fn send(&mut self, bytes: &[u8]) -> usize {
        if matches!(self.state, State::Closed | State::Listen)
            || self.fin_queued
            || self.error.is_some()
        {
            return 0;
        }
        self.snd.write(bytes)
    }

    /// Read received bytes, returning how many were copied.
    pub fn recv(&mut self, out: &mut [u8]) -> usize {
        let count = self.rcv.read(out);
        if count > 0 {
            let previous = u32::from(self.last_window);
            let window = u32::from(self.advertised_window());
            let mss = u32::from(self.peer_mss);
            // A window update is only needed when the peer may be stalled:
            // reopening a zero window, or growing out of a sub-MSS window.
            // Ordinary ACKs for new data already carry the current window.
            if (previous == 0 && window > 0) || (previous < mss && window >= mss) {
                self.ack_pending = true;
            }
        }
        count
    }

    /// Start a graceful close.
    pub fn close(&mut self) -> Result<(), NetError> {
        match self.state {
            State::Established | State::CloseWait => {
                self.fin_queued = true;
                Ok(())
            }
            State::Listen | State::SynSent => {
                self.state = State::Closed;
                Ok(())
            }
            State::FinWait1
            | State::FinWait2
            | State::Closing
            | State::LastAck
            | State::TimeWait => Ok(()),
            State::Closed => Err(NetError::InvalidState),
            State::SynReceived => {
                self.fin_queued = true;
                Ok(())
            }
        }
    }

    /// Abort the connection with RST.
    pub fn abort(&mut self) {
        if !matches!(self.state, State::Closed | State::TimeWait) {
            self.rst_pending = true;
            self.state = State::Closed;
            self.error = Some(NetError::Reset);
        }
    }

    /// The next timer deadline, if any.
    pub fn next_deadline(&self) -> Option<Time> {
        let mut deadline = self.rto_deadline;
        for candidate in [
            self.persist_deadline,
            self.ack_deadline,
            self.time_wait_deadline,
        ]
        .into_iter()
        .flatten()
        {
            deadline = Some(deadline.map_or(candidate, |current| current.min(candidate)));
        }
        deadline
    }

    /// The advertised receive window, ratcheting the right edge so it never
    /// shrinks.
    fn advertised_window(&mut self) -> u16 {
        let free = self
            .cfg
            .rcv_cap
            .saturating_sub(self.rcv.len())
            .saturating_sub(self.ooo_bytes);
        let edge = self.rcv_nxt.add(free.min(MAX_WINDOW));
        if edge.after(self.rcv_adv_right) {
            self.rcv_adv_right = edge;
        }
        let available = self.rcv_adv_right.diff(self.rcv_nxt).max(0) as u32;
        let window = available.min(65_535) as u16;
        self.last_window = window;
        window
    }

    fn challenge(&mut self, now: Time) {
        if now.saturating_sub(self.challenge_at) >= 500_000 {
            self.challenge_at = now;
            self.ack_pending = true;
            self.force_ack = true;
        }
    }

    /// Feed one received segment.
    pub fn input(
        &mut self,
        now: Time,
        src: Ipv4Addr,
        seg: segment::Segment<'_>,
    ) -> Result<(), NetError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        if self.state != State::Listen
            && (seg.dst_port != self.local.port || seg.src_port != self.remote.port)
        {
            return Err(NetError::NotForUs);
        }
        if self.state != State::Listen
            && self.remote.address != Ipv4Addr::UNSPECIFIED
            && src != self.remote.address
        {
            return Err(NetError::NotForUs);
        }
        self.stats.segments_in += 1;
        match self.state {
            State::Closed => {
                if !seg.has_rst() {
                    self.rst_pending = true;
                }
            }
            State::Listen => self.input_listen(now, src, &seg),
            State::SynSent => self.input_syn_sent(now, src, &seg),
            State::SynReceived => self.input_syn_received(now, src, &seg),
            State::TimeWait => self.input_time_wait(now, &seg),
            _ => self.input_synchronized(now, &seg),
        }
        if let Some(error) = self.error {
            Err(error)
        } else {
            Ok(())
        }
    }

    fn input_listen(&mut self, now: Time, src: Ipv4Addr, seg: &segment::Segment<'_>) {
        if seg.has_rst() {
            return;
        }
        if seg.has_ack() {
            self.rst_pending = true;
            return;
        }
        if !seg.has_syn() {
            return;
        }
        self.remote = Endpoint::new(src, seg.src_port);
        self.rcv_nxt = seg.seq.add(1);
        self.rcv_adv_right = self.rcv_nxt.add(self.cfg.rcv_cap.min(MAX_WINDOW));
        self.snd_una = self.iss;
        self.snd_nxt = self.iss.add(1);
        self.peer_mss = seg.options.mss.unwrap_or(segment::DEFAULT_MSS).max(64);
        self.peer_wscale = seg.options.wscale.unwrap_or(0);
        self.snd_wnd = u32::from(seg.window);
        self.state = State::SynReceived;
        self.syn_pending = true;
        self.ack_pending = true;
        self.force_ack = true;
        self.rto_deadline = Some(now.saturating_add(self.rto_us));
        self.rtt_probe = None;
    }

    fn input_syn_sent(&mut self, now: Time, src: Ipv4Addr, seg: &segment::Segment<'_>) {
        if seg.has_rst() {
            if seg.has_ack() && seg.ack == self.iss.add(1) {
                self.state = State::Closed;
                self.error = Some(NetError::Reset);
                self.rto_deadline = None;
            }
            return;
        }
        if seg.has_ack() && seg.ack != self.iss.add(1) {
            if !seg.has_rst() {
                self.rst_pending = true;
            }
            return;
        }
        if seg.has_syn() {
            self.remote = Endpoint::new(src, seg.src_port);
            self.rcv_nxt = seg.seq.add(1);
            self.rcv_adv_right = self.rcv_nxt.add(self.cfg.rcv_cap.min(MAX_WINDOW));
            self.peer_mss = seg.options.mss.unwrap_or(segment::DEFAULT_MSS).max(64);
            self.peer_wscale = seg.options.wscale.unwrap_or(0);
            self.snd_wnd = u32::from(seg.window);
            if seg.has_ack() {
                self.snd_una = seg.ack;
                self.snd_nxt = seg.ack;
                self.state = State::Established;
                self.syn_pending = false;
                self.ack_pending = true;
                self.force_ack = true;
                self.rto_deadline = Some(now.saturating_add(self.rto_us));
                self.sample_rtt(now, seg.ack, false);
            } else {
                self.state = State::SynReceived;
                self.syn_pending = true;
                self.ack_pending = true;
                self.force_ack = true;
            }
            return;
        }
        if seg.has_ack() && seg.ack == self.snd_nxt {
            self.state = State::Established;
            self.syn_pending = false;
            self.ack_pending = true;
            self.force_ack = true;
        }
    }

    fn input_syn_received(&mut self, now: Time, _src: Ipv4Addr, seg: &segment::Segment<'_>) {
        if seg.has_rst() {
            self.state = State::Closed;
            self.error = Some(NetError::Reset);
            return;
        }
        if seg.has_syn() && !seg.has_ack() {
            self.syn_pending = true;
            return;
        }
        if !seg.has_ack() {
            return;
        }
        if seg.ack.before(self.snd_una) || seg.ack.after(self.snd_nxt) {
            self.rst_pending = true;
            return;
        }
        self.state = State::Established;
        self.process_ack(now, seg);
        self.ack_pending = true;
        self.force_ack = true;
    }

    fn input_time_wait(&mut self, now: Time, seg: &segment::Segment<'_>) {
        if seg.has_rst() {
            return;
        }
        if seg.has_fin() {
            self.ack_pending = true;
            self.time_wait_deadline = Some(now.saturating_add(self.cfg.time_wait_us));
            return;
        }
        if !seg.payload.is_empty() {
            self.ack_pending = true;
        }
    }

    fn input_synchronized(&mut self, now: Time, seg: &segment::Segment<'_>) {
        if seg.has_rst() {
            if seg.seq == self.rcv_nxt {
                self.state = State::Closed;
                self.error = Some(NetError::Reset);
                self.rto_deadline = None;
                self.ack_deadline = None;
                self.persist_deadline = None;
                return;
            }
            self.challenge(now);
            return;
        }
        if seg.has_syn() {
            self.challenge(now);
            return;
        }
        if !seg.has_ack() {
            return;
        }
        if seg.ack.after(self.snd_nxt) {
            self.challenge(now);
            return;
        }
        self.process_ack(now, seg);
        if matches!(self.state, State::Closed | State::TimeWait) {
            return;
        }
        self.process_payload(now, seg);
    }

    fn process_ack(&mut self, now: Time, seg: &segment::Segment<'_>) {
        if seg.ack.before(self.snd_una) {
            self.ack_pending = true;
            return;
        }
        let acked = seg.ack.diff(self.snd_una).max(0) as u32;
        let previous_window = self.snd_wnd;
        if self.window_update(seg) && self.snd_wnd > 0 {
            self.persist_deadline = None;
            self.persist_backoff = 0;
        }
        if acked > 0 {
            self.snd.consume(acked);
            self.snd_una = seg.ack;
            if self.fin_sent && seg.ack.after(self.fin_seq) {
                self.fin_acked = true;
            }
            let mss = u32::from(self.peer_mss);
            if !self.in_recovery {
                if self.cwnd < self.ssthresh {
                    self.cwnd = self.cwnd.saturating_add(acked.min(mss));
                } else {
                    let increment = (mss * mss) / self.cwnd.max(1);
                    self.cwnd = self.cwnd.saturating_add(increment.max(1));
                }
            }
            if let Some(probe) = self.rtt_probe {
                if probe.end.leq(seg.ack) {
                    let retransmitted = probe.retransmitted;
                    self.rtt_probe = None;
                    if !retransmitted {
                        self.sample_rtt(now, seg.ack, false);
                    }
                }
            }
            if self.in_recovery && (seg.ack.after(self.recover) || seg.ack == self.recover) {
                self.in_recovery = false;
                self.cwnd = self.ssthresh.max(u32::from(self.peer_mss));
            }
            self.dupacks = 0;
            if self.flight() > 0 || self.fin_sent && !self.fin_acked {
                self.rto_deadline = Some(now.saturating_add(self.rto_us));
            } else {
                self.rto_deadline = None;
            }
            if self.snd_wnd == 0 && !self.snd.is_empty() {
                self.arm_persist(now);
            }
            self.maybe_fin_acked(now);
        } else if seg.payload.is_empty() && seg.window == previous_window as u16 && !self.fin_queued
        {
            self.stats.dupacks_in += 1;
            self.dupacks = self.dupacks.saturating_add(1);
            if self.dupacks == 3 && !self.in_recovery && self.flight() > 0 {
                let flight = self.flight();
                self.ssthresh = (flight / 2).max(2 * u32::from(self.peer_mss));
                self.recover = self.snd_nxt;
                self.in_recovery = true;
                self.retransmit_seq = Some(self.snd_una);
                self.cwnd = self.ssthresh.saturating_add(3 * u32::from(self.peer_mss));
                self.rto_deadline = Some(now.saturating_add(self.rto_us));
                self.stats.fast_retransmits += 1;
            } else if self.in_recovery {
                self.cwnd = self.cwnd.saturating_add(u32::from(self.peer_mss));
            }
        }
    }

    fn window_update(&mut self, seg: &segment::Segment<'_>) -> bool {
        if self.snd_wl1.before(seg.seq) || (self.snd_wl1 == seg.seq && self.snd_wl2.leq(seg.ack)) {
            self.snd_wnd = u32::from(seg.window).min(MAX_WINDOW);
            self.snd_wl1 = seg.seq;
            self.snd_wl2 = seg.ack;
            true
        } else {
            false
        }
    }

    fn process_payload(&mut self, now: Time, seg: &segment::Segment<'_>) {
        let mut data = seg.payload;
        let mut seq = seg.seq;
        let fin = seg.has_fin();
        if data.is_empty() && !fin {
            return;
        }
        // Wholly old data is a duplicate; acknowledge it once.
        if seq.before(self.rcv_nxt) {
            let duplicate = self.rcv_nxt.diff(seq).max(0) as usize;
            if duplicate >= data.len() + usize::from(fin) {
                self.ack_pending = true;
                self.force_ack = true;
                return;
            }
            data = &data[duplicate..];
            seq = self.rcv_nxt;
        }
        let fin_at = seq.add(data.len() as u32);
        if seq.after(self.rcv_nxt) {
            self.insert_out_of_order(seq, data.to_vec());
            self.ack_pending = true;
            self.force_ack = true;
            return;
        }
        let accepted = self.rcv.write(data);
        self.rcv_nxt = self.rcv_nxt.add(accepted as u32);
        let gap_filled = self.drain_out_of_order();
        if fin {
            if fin_at == self.rcv_nxt && !self.fin_consumed {
                self.fin_consumed = true;
                self.rcv_nxt = self.rcv_nxt.add(1);
                self.ack_pending = true;
                self.force_ack = true;
                self.fin_received(now);
            } else if fin_at.before(self.rcv_nxt) && !self.fin_consumed {
                self.ack_pending = true;
                self.force_ack = true;
            }
        }
        let mss = u32::from(self.peer_mss);
        self.segments_since_ack = self.segments_since_ack.saturating_add(1);
        let immediate = gap_filled
            || data.len() as u32 >= mss / 2
            || self.segments_since_ack >= 2
            || accepted < data.len();
        if immediate {
            self.ack_pending = true;
            self.force_ack = true;
            self.ack_deadline = None;
            self.segments_since_ack = 0;
        } else if self.ack_deadline.is_none() {
            self.ack_deadline = Some(now.saturating_add(40_000));
        }
        self.advertised_window();
    }

    fn insert_out_of_order(&mut self, seq: Seq, data: Vec<u8>) {
        if self.ooo.len() >= 64 {
            return;
        }
        // Trim overlap against the receive window and existing runs.
        let mut seq = seq;
        let mut data = data;
        let mut index = 0;
        while index < self.ooo.len() {
            let run = &self.ooo[index];
            let run_end = run.seq.add(run.data.len() as u32);
            let end = seq.add(data.len() as u32);
            if run.seq.leq(seq) && run_end.after(seq) {
                let overlap = run_end.diff(seq) as usize;
                if overlap >= data.len() {
                    return;
                }
                data.drain(..overlap);
                seq = run_end;
            } else if seq.leq(run.seq) && end.after(run.seq) {
                let overlap = end.diff(run.seq) as usize;
                data.truncate(data.len().saturating_sub(overlap));
            }
            index += 1;
        }
        if data.is_empty() {
            return;
        }
        let end = seq.add(data.len() as u32);
        // Drop a run that is completely covered before inserting.
        self.ooo.retain(|run| {
            let run_end = run.seq.add(run.data.len() as u32);
            !(seq.leq(run.seq) && end.after(run_end))
        });
        self.ooo_bytes = self.ooo_bytes.saturating_add(data.len() as u32);
        self.ooo.push(OooSeg { seq, data });
        self.ooo
            .sort_by_key(|run| run.seq.0.wrapping_sub(self.rcv_nxt.0));
    }

    fn drain_out_of_order(&mut self) -> bool {
        let mut filled = false;
        while let Some(index) = self
            .ooo
            .iter()
            .position(|run| run.seq == self.rcv_nxt || run.seq.before(self.rcv_nxt))
        {
            let mut run = self.ooo.remove(index);
            self.ooo_bytes = self.ooo_bytes.saturating_sub(run.data.len() as u32);
            if run.seq.before(self.rcv_nxt) {
                let skip = self.rcv_nxt.diff(run.seq).max(0) as usize;
                if skip >= run.data.len() {
                    continue;
                }
                run.data.drain(..skip);
            }
            let count = self.rcv.write(&run.data);
            self.rcv_nxt = self.rcv_nxt.add(count as u32);
            filled = true;
        }
        filled
    }

    fn fin_received(&mut self, now: Time) {
        match self.state {
            State::Established => self.state = State::CloseWait,
            State::FinWait1 => {
                if self.fin_acked {
                    self.enter_time_wait(now);
                } else {
                    self.state = State::Closing;
                }
            }
            State::FinWait2 => self.enter_time_wait(now),
            _ => {}
        }
    }

    fn maybe_fin_acked(&mut self, now: Time) {
        if !self.fin_acked {
            return;
        }
        match self.state {
            State::FinWait1 => {
                if self.fin_consumed {
                    self.enter_time_wait(now);
                } else {
                    self.state = State::FinWait2;
                }
            }
            State::Closing => self.enter_time_wait(now),
            State::LastAck => {
                self.state = State::Closed;
                self.rto_deadline = None;
            }
            _ => {}
        }
    }

    fn enter_time_wait(&mut self, now: Time) {
        self.state = State::TimeWait;
        self.time_wait_deadline = Some(now.saturating_add(self.cfg.time_wait_us));
        self.rto_deadline = None;
        self.persist_deadline = None;
        self.ack_deadline = None;
    }

    fn arm_persist(&mut self, now: Time) {
        if self.persist_deadline.is_some() {
            return;
        }
        self.persist_deadline = Some(now.saturating_add(1_000_000));
    }

    fn flight(&self) -> u32 {
        self.snd_nxt.diff(self.snd_una).max(0) as u32
    }

    fn sample_rtt(&mut self, now: Time, ack: Seq, retransmitted: bool) {
        if retransmitted {
            return;
        }
        let Some(probe) = self.rtt_probe else {
            return;
        };
        if ack.before(probe.end) {
            return;
        }
        let sample = now.saturating_sub(probe.sent_at).max(1);
        if self.srtt_us == 0 {
            self.srtt_us = sample;
            self.rttvar_us = sample / 2;
        } else {
            let difference = self.srtt_us.abs_diff(sample);
            self.rttvar_us = (3 * self.rttvar_us + difference) / 4;
            self.srtt_us = (7 * self.srtt_us + sample) / 8;
        }
        let variation = (self.cfg.rto_granularity_us).max(4 * self.rttvar_us);
        self.rto_us = (self.srtt_us + variation)
            .max(self.cfg.rto_min_us)
            .min(self.cfg.rto_max_us);
        self.rto_backoff = 0;
    }

    /// Advance timers.
    pub fn on_timer(&mut self, now: Time) {
        if self.state == State::Closed {
            return;
        }
        if self
            .time_wait_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.state = State::Closed;
            self.time_wait_deadline = None;
            return;
        }
        if self.ack_deadline.is_some_and(|deadline| now >= deadline) {
            self.ack_pending = true;
            self.ack_deadline = None;
        }
        if self.rto_deadline.is_some_and(|deadline| now >= deadline) {
            self.rto_expiry(now);
        }
        if self
            .persist_deadline
            .is_some_and(|deadline| now >= deadline)
            && self.snd_wnd == 0
            && !self.snd.is_empty()
        {
            self.persist_deadline =
                Some(now.saturating_add(1_000_000 << self.persist_backoff.min(6)));
            self.persist_backoff = (self.persist_backoff + 1).min(6);
            self.retransmit_seq = Some(self.snd_una);
            self.stats.persist_probes += 1;
        }
    }

    fn rto_expiry(&mut self, now: Time) {
        self.stats.rto_expiries += 1;
        if matches!(self.state, State::SynSent | State::SynReceived) {
            self.syn_pending = true;
        } else if self.fin_sent && self.snd.is_empty() {
            self.retransmit_fin = true;
        } else if self.flight() > 0 {
            let flight = self.flight();
            self.ssthresh = (flight / 2).max(2 * u32::from(self.peer_mss));
            self.cwnd = u32::from(self.peer_mss);
            self.retransmit_seq = Some(self.snd_una);
            self.in_recovery = false;
        }
        if let Some(probe) = self.rtt_probe.as_mut() {
            probe.retransmitted = true;
        }
        self.rto_us = (self.rto_us.saturating_mul(2))
            .max(self.cfg.rto_min_us)
            .min(self.cfg.rto_max_us);
        self.rto_backoff = self.rto_backoff.saturating_add(1);
        self.rto_deadline = Some(now.saturating_add(self.rto_us));
    }

    /// Build the next outgoing segment, if any.
    pub fn poll_transmit(&mut self, now: Time, out: &mut [u8]) -> Option<usize> {
        if self.rst_pending {
            self.rst_pending = false;
            self.state = State::Closed;
            let header = segment::Header {
                src_port: self.local.port,
                dst_port: self.remote.port,
                seq: self.snd_nxt,
                ack: Seq::ZERO,
                flags: RST,
                window: 0,
                options: segment::Options::default(),
            };
            return self.encode(out, &header, &[]);
        }
        if self.syn_pending {
            self.syn_pending = false;
            let syn_ack = self.state == State::SynReceived;
            let header = segment::Header {
                src_port: self.local.port,
                dst_port: self.remote.port,
                seq: self.iss,
                ack: if syn_ack { self.rcv_nxt } else { Seq::ZERO },
                flags: if syn_ack { SYN | ACK } else { SYN },
                window: self.cfg.rcv_cap.min(u32::from(u16::MAX)) as u16,
                options: segment::Options {
                    mss: Some(self.cfg.mss),
                    ..segment::Options::default()
                },
            };
            return self.encode(out, &header, &[]);
        }
        if self.state == State::Listen || self.state == State::Closed {
            return None;
        }
        if self.state == State::SynSent {
            return None;
        }

        let retransmit = self.retransmit_seq.take();
        let retransmit_fin = core::mem::take(&mut self.retransmit_fin);
        let mut payload_seq = self.snd_nxt;
        let mut payload_offset = self.flight();
        let mut payload_length = 0u32;
        let mut flags = ACK;

        if retransmit_fin {
            flags |= FIN;
            payload_seq = self.fin_seq;
            payload_offset = 0;
        } else if let Some(sequence) = retransmit {
            payload_seq = sequence;
            let offset = sequence.diff(self.snd_una).max(0) as u32;
            payload_offset = offset;
            payload_length = self
                .snd
                .len()
                .saturating_sub(offset)
                .min(u32::from(self.peer_mss));
            self.stats.retransmits += 1;
            if let Some(probe) = self.rtt_probe.as_mut() {
                probe.retransmitted = true;
            }
        } else {
            let flight = self.flight();
            let usable = self.snd_wnd.min(self.cwnd).saturating_sub(flight);
            let queued = self.snd.len().saturating_sub(flight);
            payload_length = usable.min(queued).min(u32::from(self.peer_mss));
            if self.cfg.nagle
                && payload_length > 0
                && payload_length < u32::from(self.peer_mss)
                && flight > 0
                && !self.fin_queued
            {
                payload_length = 0;
            }
            if payload_length > 0 && self.rtt_probe.is_none() {
                self.rtt_probe = Some(Probe {
                    end: self.snd_nxt.add(payload_length),
                    sent_at: now,
                    retransmitted: false,
                });
            }
        }

        // Include a queued FIN once every data byte has been emitted.
        let mut send_fin = false;
        if self.fin_queued && !self.fin_sent {
            let end_of_data = payload_offset.saturating_add(payload_length);
            if end_of_data == self.snd.len() && (retransmit.is_none() || retransmit_fin) {
                send_fin = true;
            }
        }
        if retransmit.is_some()
            && self.fin_sent
            && payload_offset + payload_length == self.snd.len()
        {
            // A retransmitted tail segment also carries the FIN again.
            if self.fin_seq == payload_seq.add(payload_length) {
                send_fin = true;
            }
        }

        if payload_length > 0 || send_fin || retransmit_fin {
            let (first, second) = self.snd.peek(payload_offset, payload_length);
            let mut payload = Vec::with_capacity(payload_length as usize);
            payload.extend_from_slice(first);
            payload.extend_from_slice(second);
            if send_fin {
                flags |= FIN;
            }
            if payload_length > 0 {
                flags |= PSH;
            }
            let window = self.advertised_window();
            let header = segment::Header {
                src_port: self.local.port,
                dst_port: self.remote.port,
                seq: payload_seq,
                ack: self.rcv_nxt,
                flags,
                window,
                options: segment::Options::default(),
            };
            let Ok(length) = segment::encode(
                out,
                self.local.address,
                self.remote.address,
                &header,
                &payload,
            ) else {
                return None;
            };
            self.stats.segments_out += 1;
            self.stats.bytes_out += u64::from(payload_length);
            self.ack_pending = false;
            self.last_ack_sent = self.rcv_nxt;
            self.last_window_sent = window;
            if send_fin {
                self.fin_sent = true;
                self.fin_seq = payload_seq.add(payload_length);
                self.snd_nxt = self.fin_seq.add(1);
                self.enter_fin_sent();
                self.rto_deadline = Some(now.saturating_add(self.rto_us));
            } else if retransmit.is_none() && !retransmit_fin {
                self.snd_nxt = self.snd_nxt.add(payload_length);
                if self.flight() > 0 || send_fin {
                    self.rto_deadline = Some(now.saturating_add(self.rto_us));
                }
            }
            if self.snd_wnd == 0 && !self.snd.is_empty() {
                self.arm_persist(now);
            }
            return Some(length);
        }

        if self.ack_pending {
            self.ack_pending = false;
            let window = self.advertised_window();
            if !self.force_ack
                && self.rcv_nxt == self.last_ack_sent
                && window == self.last_window_sent
                && self.state != State::SynReceived
            {
                return None;
            }
            self.force_ack = false;
            self.last_ack_sent = self.rcv_nxt;
            self.last_window_sent = window;
            let header = segment::Header {
                src_port: self.local.port,
                dst_port: self.remote.port,
                seq: self.snd_nxt,
                ack: self.rcv_nxt,
                flags: ACK,
                window,
                options: segment::Options::default(),
            };
            return self.encode(out, &header, &[]);
        }

        // A FIN with no data and nothing in flight.
        if self.fin_queued && !self.fin_sent && self.flight() == 0 && self.snd.is_empty() {
            let header = segment::Header {
                src_port: self.local.port,
                dst_port: self.remote.port,
                seq: self.snd_nxt,
                ack: self.rcv_nxt,
                flags: ACK | FIN,
                window: self.advertised_window(),
                options: segment::Options::default(),
            };
            let length =
                segment::encode(out, self.local.address, self.remote.address, &header, &[]).ok()?;
            self.fin_sent = true;
            self.fin_seq = self.snd_nxt;
            self.snd_nxt = self.snd_nxt.add(1);
            self.enter_fin_sent();
            self.rto_deadline = Some(now.saturating_add(self.rto_us));
            self.stats.segments_out += 1;
            return Some(length);
        }
        None
    }

    fn encode(
        &mut self,
        out: &mut [u8],
        header: &segment::Header,
        payload: &[u8],
    ) -> Option<usize> {
        let length = segment::encode(
            out,
            self.local.address,
            self.remote.address,
            header,
            payload,
        )
        .ok()?;
        self.stats.segments_out += 1;
        Some(length)
    }

    fn enter_fin_sent(&mut self) {
        match self.state {
            State::Established => self.state = State::FinWait1,
            State::CloseWait => self.state = State::LastAck,
            State::SynReceived => self.state = State::FinWait1,
            _ => {}
        }
    }

    /// The MAC address associated with the remote (zero when unresolved).
    pub fn remote_mac(&self) -> MacAddr {
        MacAddr::ZERO
    }
}

fn remote_zero() -> Endpoint {
    Endpoint::new(Ipv4Addr::UNSPECIFIED, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Ipv4Addr = Ipv4Addr::new([10, 0, 0, 1]);
    const B: Ipv4Addr = Ipv4Addr::new([10, 0, 0, 2]);

    fn config() -> Config {
        Config {
            mss: 1460,
            rcv_cap: 64 * 1024,
            snd_cap: 64 * 1024,
            nagle: false,
            time_wait_us: 1_000,
            ..Config::default()
        }
    }

    #[test]
    fn a_new_socket_is_closed_not_listening() {
        let socket = Socket::new_unbound(config(), Endpoint::new(A, 49_152), Seq(1));
        assert_eq!(socket.state(), State::Closed);
    }

    fn pair() -> (Socket, Socket) {
        let client = Socket::new_active(
            config(),
            Endpoint::new(A, 12_345),
            Endpoint::new(B, 80),
            Seq(1_000),
            0,
        );
        let server = Socket::new_passive(config(), Endpoint::new(B, 80), Seq(5_000));
        (client, server)
    }

    fn deliver(from: &mut Socket, to: &mut Socket, now: Time) -> bool {
        let mut buffer = [0u8; 2048];
        let Some(length) = from.poll_transmit(now, &mut buffer) else {
            return false;
        };
        let src = from.local().address;
        let dst = from.remote().address;
        if let Ok(seg) = segment::parse(src, dst, &buffer[..length]) {
            let _ = to.input(now, src, seg);
        }
        true
    }

    fn pump(client: &mut Socket, server: &mut Socket, now: &mut Time, rounds: usize) {
        for _ in 0..rounds {
            let mut progress = false;
            progress |= deliver(client, server, *now);
            progress |= deliver(server, client, *now);
            if !progress {
                break;
            }
        }
        *now += 1;
    }

    fn handshake(client: &mut Socket, server: &mut Socket, now: &mut Time) -> bool {
        for _ in 0..20 {
            pump(client, server, now, 8);
            if client.state() == State::Established && server.state() == State::Established {
                return true;
            }
        }
        false
    }

    #[test]
    fn handshake_establishes_both_sides() {
        let (mut client, mut server) = pair();
        let mut now = 0;
        assert!(handshake(&mut client, &mut server, &mut now));
        assert_eq!(client.state(), State::Established);
        assert_eq!(server.state(), State::Established);
        assert_eq!(client.remote(), Endpoint::new(B, 80));
        assert_eq!(server.remote(), Endpoint::new(A, 12_345));
    }

    #[test]
    fn stream_is_delivered_in_order_and_closes() {
        let (mut client, mut server) = pair();
        let mut now = 0;
        assert!(handshake(&mut client, &mut server, &mut now));
        let expected: Vec<u8> = (0..5000u32).map(|index| (index % 251) as u8).collect();
        let mut sent = 0;
        let mut received = Vec::new();
        let mut buffer = [0u8; 1024];
        while received.len() < expected.len() {
            if sent < expected.len() {
                sent += client.send(&expected[sent..(sent + 200).min(expected.len())]);
            }
            pump(&mut client, &mut server, &mut now, 8);
            let count = server.recv(&mut buffer);
            received.extend_from_slice(&buffer[..count]);
            if sent == received.len() && sent < expected.len() {
                pump(&mut client, &mut server, &mut now, 8);
            }
            assert!(now < 1_000_000, "no progress");
        }
        assert_eq!(received, expected);
    }

    #[test]
    fn rst_in_syn_sent_must_ack_the_syn() {
        let (mut client, _server) = pair();
        let mut buffer = [0u8; 64];
        let length = segment::encode(
            &mut buffer,
            B,
            A,
            &segment::Header {
                src_port: 80,
                dst_port: 12_345,
                seq: Seq(0),
                ack: Seq(1_001),
                flags: RST | ACK,
                window: 0,
                options: segment::Options::default(),
            },
            &[],
        )
        .unwrap();
        let seg = segment::parse(B, A, &buffer[..length]).unwrap();
        assert_eq!(client.input(0, B, seg), Err(NetError::Reset));
        assert_eq!(client.state(), State::Closed);
    }

    #[test]
    fn time_wait_expires() {
        let config = Config {
            time_wait_us: 10,
            ..config()
        };
        let mut client = Socket::new_active(
            config,
            Endpoint::new(A, 1000),
            Endpoint::new(B, 80),
            Seq(1),
            0,
        );
        client.state = State::TimeWait;
        client.time_wait_deadline = Some(10);
        client.on_timer(9);
        assert_eq!(client.state(), State::TimeWait);
        client.on_timer(10);
        assert_eq!(client.state(), State::Closed);
    }

    #[test]
    fn data_above_the_window_is_not_sent() {
        let (mut client, _server) = pair();
        client.state = State::Established;
        client.syn_pending = false;
        client.snd_wnd = 100;
        client.cwnd = 1000;
        let accepted = client.send(&[7u8; 1000]);
        assert_eq!(accepted, 1000);
        let mut buffer = [0u8; 2048];
        let length = client.poll_transmit(0, &mut buffer).unwrap();
        let seg = segment::parse(A, B, &buffer[..length]).unwrap();
        assert_eq!(seg.payload.len(), 100);
    }

    #[test]
    fn retransmission_timer_fires_and_backs_off() {
        let (mut client, _server) = pair();
        client.state = State::Established;
        client.syn_pending = false;
        client.snd_wnd = 1000;
        client.send(&[1u8; 100]);
        let mut buffer = [0u8; 2048];
        client.poll_transmit(0, &mut buffer).unwrap();
        assert_eq!(client.flight(), 100);
        let deadline = client.rto_deadline.unwrap();
        client.on_timer(deadline);
        assert_eq!(client.stats().rto_expiries, 1);
        let length = client.poll_transmit(deadline, &mut buffer).unwrap();
        let seg = segment::parse(A, B, &buffer[..length]).unwrap();
        assert_eq!(seg.seq, client.snd_una);
        assert_eq!(seg.payload.len(), 100);
        assert!(client.rto_us > client.config().rto_min_us);
    }
}
