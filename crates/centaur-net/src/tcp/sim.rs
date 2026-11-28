//! Deterministic simulated TCP link.
//!
//! Two [`Socket`]s exchange real IPv4/TCP datagrams through a seeded link that
//! can drop, duplicate, delay, reorder, and corrupt segments. Virtual time is a
//! plain `u64` microsecond counter, so `(seed, scenario)` reproduces a run
//! exactly.
//!
//! The application invariant is checked byte by byte: the received stream must
//! always be a prefix of the generated stream, and at the end it must be the
//! whole stream. Loss, duplication, and reordering may only affect packets, not
//! the byte stream the application sees.

use alloc::vec::Vec;

use crate::ipv4;
use crate::rng::SplitMix64;
use crate::tcp::segment;
use crate::tcp::seq::Seq;
use crate::tcp::{Config, Endpoint, Socket, State, Time};
use crate::Ipv4Addr;

const CLIENT_IP: Ipv4Addr = Ipv4Addr::new([10, 0, 0, 1]);
const SERVER_IP: Ipv4Addr = Ipv4Addr::new([10, 0, 0, 2]);
const CLIENT_PORT: u16 = 40_000;
const SERVER_PORT: u16 = 80;
const STEP_LIMIT: u64 = 2_000_000;

/// Fault parameters for the simulated link.
#[derive(Clone, Copy, Debug)]
pub struct LinkConfig {
    /// Drop probability in parts per million.
    pub drop_ppm: u32,
    /// Duplicate probability in parts per million.
    pub duplicate_ppm: u32,
    /// Bit-corruption probability in parts per million.
    pub corrupt_ppm: u32,
    /// Minimum one-way delay.
    pub delay_min_us: u32,
    /// Maximum one-way delay.
    pub delay_max_us: u32,
    /// Maximum queued datagrams.
    pub queue_capacity: usize,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            drop_ppm: 0,
            duplicate_ppm: 0,
            corrupt_ppm: 0,
            delay_min_us: 500,
            delay_max_us: 1_500,
            queue_capacity: 512,
        }
    }
}

/// Why a simulation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimError {
    /// The link queue overflowed.
    QueueFull,
    /// The handshake did not complete.
    Handshake,
    /// No progress was made.
    NoProgress,
    /// The step limit was reached.
    StepLimit,
    /// The received byte at `index` was wrong.
    WrongByte {
        /// Offset of the first incorrect byte.
        index: u64,
    },
    /// The peer's FIN was not delivered.
    NotClosed,
    /// A socket reported an unexpected state.
    State,
}

impl core::fmt::Display for SimError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            SimError::QueueFull => f.write_str("link queue full"),
            SimError::Handshake => f.write_str("handshake did not complete"),
            SimError::NoProgress => f.write_str("no progress"),
            SimError::StepLimit => f.write_str("step limit"),
            SimError::WrongByte { index } => write!(f, "wrong byte at {index}"),
            SimError::NotClosed => f.write_str("connection did not close"),
            SimError::State => f.write_str("unexpected socket state"),
        }
    }
}

/// Result of a successful run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimResult {
    /// Bytes transferred.
    pub bytes: u64,
    /// Client retransmissions.
    pub retransmits: u64,
    /// Retransmission timeouts.
    pub rto_expiries: u64,
    /// Duplicate ACKs observed by the client.
    pub dupacks: u64,
    /// Corrupted segments rejected by the receiver.
    pub checksum_errors: u64,
    /// Virtual microseconds elapsed.
    pub elapsed_us: u64,
}

#[derive(Clone, Debug)]
struct Pending {
    at: Time,
    id: u64,
    datagram: Vec<u8>,
}

struct Link {
    config: LinkConfig,
    rng: SplitMix64,
    queue: Vec<Pending>,
    next_id: u64,
}

impl Link {
    fn new(config: LinkConfig, seed: u64) -> Self {
        Self {
            config,
            rng: SplitMix64::new(seed),
            queue: Vec::new(),
            next_id: 0,
        }
    }

    fn send(&mut self, now: Time, datagram: &[u8]) -> Result<(), SimError> {
        if self.rng.chance(self.config.drop_ppm / 10_000) {
            return Ok(());
        }
        self.enqueue(now, datagram.to_vec())?;
        if self.rng.chance(self.config.duplicate_ppm / 10_000) {
            self.enqueue(now, datagram.to_vec())?;
        }
        Ok(())
    }

    fn enqueue(&mut self, now: Time, mut datagram: Vec<u8>) -> Result<(), SimError> {
        if self.queue.len() >= self.config.queue_capacity {
            return Err(SimError::QueueFull);
        }
        if self.rng.chance(self.config.corrupt_ppm / 10_000) && datagram.len() > 44 {
            let index = 40 + self.rng.below((datagram.len() - 40) as u32) as usize;
            datagram[index] ^= 1 << (self.rng.below(8) as u8);
        }
        let span = self
            .config
            .delay_max_us
            .saturating_sub(self.config.delay_min_us)
            .max(1);
        let delay = u64::from(self.config.delay_min_us + self.rng.below(span));
        self.queue.push(Pending {
            at: now.saturating_add(delay),
            id: self.next_id,
            datagram,
        });
        self.next_id = self.next_id.wrapping_add(1);
        self.queue.sort_by_key(|pending| (pending.at, pending.id));
        Ok(())
    }

    fn next_at(&self) -> Option<Time> {
        self.queue.first().map(|pending| pending.at)
    }

    fn receive_due(&mut self, now: Time) -> Option<Vec<u8>> {
        if self.queue.first().is_some_and(|pending| pending.at <= now) {
            Some(self.queue.remove(0).datagram)
        } else {
            None
        }
    }
}

/// A generated byte at `index`.
fn pattern(index: u64) -> u8 {
    (index.wrapping_mul(31).wrapping_add(7) & 0xFF) as u8
}

struct Driver {
    client: Socket,
    server: Socket,
    link: Link,
    now: Time,
    sent: u64,
    received: u64,
    total: u64,
    checksum_errors: u64,
    identification: u16,
    client_closed: bool,
    server_closed: bool,
}

impl Driver {
    fn new(seed: u64, config: Config, link_config: LinkConfig, total: u64, iss: u32) -> Self {
        let client = Socket::new_active(
            config,
            Endpoint::new(CLIENT_IP, CLIENT_PORT),
            Endpoint::new(SERVER_IP, SERVER_PORT),
            Seq(iss),
            0,
        );
        let server =
            Socket::new_passive(config, Endpoint::new(SERVER_IP, SERVER_PORT), Seq(0x4000));
        Self {
            client,
            server,
            link: Link::new(link_config, seed),
            now: 0,
            sent: 0,
            received: 0,
            total,
            checksum_errors: 0,
            identification: 1,
            client_closed: false,
            server_closed: false,
        }
    }

    fn emit(&mut self, from_client: bool) -> Result<bool, SimError> {
        let mut scratch = [0u8; 2048];
        let (source, destination) = if from_client {
            (CLIENT_IP, SERVER_IP)
        } else {
            (SERVER_IP, CLIENT_IP)
        };
        let socket = if from_client {
            &mut self.client
        } else {
            &mut self.server
        };
        let Some(length) = socket.poll_transmit(self.now, &mut scratch) else {
            return Ok(false);
        };
        let mut datagram = [0u8; 2048];
        let total = ipv4::build(
            &mut datagram,
            source,
            destination,
            ipv4::PROTO_TCP,
            64,
            self.identification,
            &scratch[..length],
        )
        .map_err(|_| SimError::State)?;
        self.identification = self.identification.wrapping_add(1);
        self.link.send(self.now, &datagram[..total])?;
        Ok(true)
    }

    fn deliver(&mut self, datagram: &[u8]) {
        let Ok(packet) = ipv4::parse(datagram) else {
            return;
        };
        if packet.header.protocol != ipv4::PROTO_TCP {
            return;
        }
        let Ok(segment) = segment::parse(
            packet.header.source,
            packet.header.destination,
            packet.payload,
        ) else {
            self.checksum_errors += 1;
            return;
        };
        let (socket, source) = if packet.header.source == CLIENT_IP {
            (&mut self.server, CLIENT_IP)
        } else {
            (&mut self.client, SERVER_IP)
        };
        let _ = socket.input(self.now, source, segment);
    }

    fn timers(&mut self) {
        for socket in [&mut self.client, &mut self.server] {
            if socket
                .next_deadline()
                .is_some_and(|deadline| deadline <= self.now)
            {
                socket.on_timer(self.now);
            }
        }
    }

    fn handshake(&mut self) -> Result<(), SimError> {
        for _ in 0..10_000 {
            self.timers();
            while let Some(datagram) = self.link.receive_due(self.now) {
                self.deliver(&datagram);
            }
            let mut progress = false;
            for _ in 0..64 {
                if !self.emit(true)? {
                    break;
                }
                progress = true;
            }
            for _ in 0..64 {
                if !self.emit(false)? {
                    break;
                }
                progress = true;
            }
            if self.client.state() == State::Established
                && self.server.state() == State::Established
            {
                return Ok(());
            }
            if matches!(self.client.state(), State::Closed | State::Listen)
                || self.client.error().is_some()
            {
                return Err(SimError::Handshake);
            }
            self.advance(progress);
        }
        Err(SimError::Handshake)
    }

    fn advance(&mut self, progress: bool) {
        let next = [
            self.link.next_at(),
            self.client.next_deadline(),
            self.server.next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(self.now + 1_000);
        self.now = if progress {
            self.now.saturating_add(1)
        } else {
            next.max(self.now + 1)
        };
    }

    fn transfer(&mut self) -> Result<(), SimError> {
        let mut scratch = [0u8; 8192];
        let mut received_scratch = [0u8; 8192];
        for _ in 0..STEP_LIMIT {
            self.timers();
            while let Some(datagram) = self.link.receive_due(self.now) {
                self.deliver(&datagram);
            }
            for _ in 0..64 {
                if !self.emit(true)? {
                    break;
                }
            }
            for _ in 0..64 {
                if !self.emit(false)? {
                    break;
                }
            }

            // Application: generate data and verify what the server reads.
            if self.sent < self.total {
                let room = (self.total - self.sent).min(scratch.len() as u64) as usize;
                for (offset, byte) in scratch[..room].iter_mut().enumerate() {
                    *byte = pattern(self.sent + offset as u64);
                }
                let accepted = self.client.send(&scratch[..room]);
                self.sent += accepted as u64;
            }
            let count = self.server.recv(&mut received_scratch);
            for (offset, byte) in received_scratch[..count].iter().enumerate() {
                let index = self.received + offset as u64;
                if index >= self.total {
                    return Err(SimError::WrongByte { index });
                }
                if *byte != pattern(index) {
                    return Err(SimError::WrongByte { index });
                }
            }
            self.received += count as u64;

            if self.sent == self.total
                && self.received == self.total
                && !self.client_closed
                && self.client.send_pending() == 0
            {
                let _ = self.client.close();
                self.client_closed = true;
            }
            if self.client_closed
                && self.server.is_eof()
                && self.server.recv_pending() == 0
                && !self.server_closed
            {
                let _ = self.server.close();
                self.server_closed = true;
            }
            if self.client.state() == State::Closed && self.server.state() == State::Closed {
                return Ok(());
            }
            if self.client.error().is_some() || self.server.error().is_some() {
                return Err(SimError::State);
            }
            self.advance(count > 0 || self.sent < self.total);
        }
        Err(SimError::StepLimit)
    }

    fn run(mut self) -> Result<SimResult, SimError> {
        self.handshake()?;
        self.transfer()?;
        Ok(SimResult {
            bytes: self.received,
            retransmits: self.client.stats().retransmits,
            rto_expiries: self.client.stats().rto_expiries,
            dupacks: self.client.stats().dupacks_in,
            checksum_errors: self.checksum_errors,
            elapsed_us: self.now,
        })
    }
}

/// Run one scenario with the given total byte count.
pub fn run(
    seed: u64,
    config: Config,
    link: LinkConfig,
    total: u64,
    iss: u32,
) -> Result<SimResult, SimError> {
    Driver::new(seed, config, link, total, iss).run()
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    fn base_config() -> Config {
        Config {
            mss: 1460,
            rcv_cap: 32 * 1024,
            snd_cap: 32 * 1024,
            nagle: false,
            time_wait_us: 5_000,
            rto_initial_us: 100_000,
            rto_min_us: 50_000,
            rto_max_us: 1_000_000,
            rto_granularity_us: 1_000,
        }
    }

    #[test]
    fn clean_link_preserves_the_stream() {
        // A constant delay is the only way a link is genuinely clean: jitter
        // reorders packets, which legitimately produces duplicate ACKs.
        let link = LinkConfig {
            delay_min_us: 1_000,
            delay_max_us: 1_000,
            ..LinkConfig::default()
        };
        let result = run(1, base_config(), link, 256 * 1024, 1_000).unwrap();
        assert_eq!(result.bytes, 256 * 1024, "{result:?}");
        assert_eq!(result.retransmits, 0, "{result:?}");
    }

    #[test]
    fn lossy_link_preserves_the_stream_and_retransmits() {
        let link = LinkConfig {
            drop_ppm: 50_000,
            delay_min_us: 500,
            delay_max_us: 20_000,
            ..LinkConfig::default()
        };
        let result = run(2, base_config(), link, 128 * 1024, 7_000).unwrap();
        assert_eq!(result.bytes, 128 * 1024);
        assert!(result.retransmits > 0);
    }

    #[test]
    fn duplicates_and_reordering_are_hidden() {
        let link = LinkConfig {
            duplicate_ppm: 50_000,
            delay_min_us: 100,
            delay_max_us: 50_000,
            ..LinkConfig::default()
        };
        let result = run(3, base_config(), link, 64 * 1024, 0xFFFF_0000).unwrap();
        assert_eq!(result.bytes, 64 * 1024);
        assert_eq!(result.checksum_errors, 0);
    }

    #[test]
    fn chaos_link_still_delivers_every_byte() {
        let link = LinkConfig {
            drop_ppm: 30_000,
            duplicate_ppm: 20_000,
            corrupt_ppm: 200_000,
            delay_min_us: 200,
            delay_max_us: 100_000,
            ..LinkConfig::default()
        };
        let result = run(4, base_config(), link, 16 * 1024, 123).unwrap();
        assert_eq!(result.bytes, 16 * 1024);
        assert!(result.checksum_errors > 0, "{result:?}");
    }

    #[test]
    fn small_mss_and_wrapped_sequence_numbers() {
        let config = Config {
            mss: 536,
            ..base_config()
        };
        let result = run(5, config, LinkConfig::default(), 64 * 1024, 0xFFFF_FF00).unwrap();
        assert_eq!(result.bytes, 64 * 1024);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(16))]
        #[test]
        fn random_links_never_expose_loss_duplication_or_reordering(
            seed in 0u64..u64::MAX,
            drop_ppm in 0u32..50_000,
            duplicate_ppm in 0u32..20_000,
            delay in 100u32..20_000,
        ) {
            let link = LinkConfig {
                drop_ppm,
                duplicate_ppm,
                delay_min_us: 100,
                delay_max_us: delay,
                ..LinkConfig::default()
            };
            let result = run(seed, base_config(), link, 16 * 1024, seed as u32)
                .map_err(|error| proptest::test_runner::TestCaseError::fail(alloc::format!("{error}")))?;
            proptest::prop_assert_eq!(result.bytes, 16 * 1024);
        }
    }
}
