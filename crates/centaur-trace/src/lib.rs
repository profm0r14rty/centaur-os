//! Hoofprint: CentaurOS's always-available, fixed-size trace rings.
//!
//! Hoofprint deliberately does almost nothing in the hot path: an `Event` is
//! exactly 32 bytes, every CPU owns a private overwrite ring, and writing an
//! event is one atomic increment plus a handful of stores. There is no
//! allocation, no lock, and no formatting on the recording path. Two readers
//! are built on top: a panic-time dumper that walks the rings in place, and a
//! Chrome-trace encoder for Perfetto.
//!
//! # Record layout
//!
//! | offset | field      | meaning                                  |
//! |-------:|------------|------------------------------------------|
//! | 0      | `tsc`      | raw timestamp counter                    |
//! | 8      | `seq`      | 1-based write sequence, `0` while writing|
//! | 12     | `cpu`      | dense CPU index                          |
//! | 14     | `id`       | compile-time event id                    |
//! | 16     | `a`        | first argument                           |
//! | 20     | `b`        | second argument                          |
//! | 24     | `c`        | third argument                           |
//! | 28     | `reserved` | zero; keeps the record 32-byte aligned    |
//!
//! The single writer per CPU stores `seq = 0`, fills the body, then publishes
//! the expected sequence. A reader copies the body and accepts it only when the
//! sequence still matches. On x86-64 the writer's release fence plus TSO
//! store ordering make that check sufficient to reject a torn, overwritten
//! record. A record caught mid-write is skipped: losing one event is fine for
//! a best-effort flight recorder, and the alternative would be a lock.
//!
//! # Why an overwrite ring
//!
//! Tracing must remain cheap even when the machine is under attack or about to
//! panic. A ring that never blocks and never allocates is preferable to a
//! reliable queue that can stall the caller. Readers see at most the last
//! [`RING_CAPACITY`] events per CPU; that is the entire contract.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]

#[cfg(test)]
extern crate alloc;

pub mod chrome;
pub mod events;

pub use chrome::write_chrome_json;
pub use events::{
    CONTEXT_SWITCH, DISK_READ, DISK_WRITE, IRQ, NET_RX, NET_TX, PAGE_FAULT, PANIC, RING_COMPLETE,
    RING_SUBMIT, SLAB_ALLOC, SLAB_FREE, SPLASH_END, SPLASH_START, SYSCALL_ENTER, SYSCALL_EXIT,
    TRACE_OFF, TRACE_ON,
};

use core::cell::UnsafeCell;
use core::sync::atomic::{fence, AtomicU64, Ordering};

/// Size of one trace record in bytes.
pub const EVENT_SIZE: usize = 32;
/// Records retained per CPU. 1024 records is 32 KiB of BSS per CPU.
pub const RING_CAPACITY: usize = 1024;

/// A compile-time event identifier.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventId(u16);

impl EventId {
    /// Build an event id from its raw value. Zero is reserved for "none".
    pub const fn new(raw: u16) -> Self {
        Self(raw)
    }

    /// The raw numeric value.
    pub const fn raw(self) -> u16 {
        self.0
    }
}

/// One fixed-size trace record.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Event {
    /// Raw timestamp counter at the record site.
    pub tsc: u64,
    /// 1-based write sequence; `0` means the record is being written.
    pub seq: u32,
    /// Dense CPU index of the writer.
    pub cpu: u16,
    /// Compile-time event id.
    pub id: u16,
    /// First event argument (meaning is per event id).
    pub a: u32,
    /// Second event argument.
    pub b: u32,
    /// Third event argument.
    pub c: u32,
    /// Reserved; always zero.
    pub reserved: u32,
}

impl Event {
    /// The all-zero seed record.
    pub const EMPTY: Self = Self {
        tsc: 0,
        seq: 0,
        cpu: 0,
        id: 0,
        a: 0,
        b: 0,
        c: 0,
        reserved: 0,
    };
}

// These offsets are part of the ABI with the kernel and the crash dump format.
const _: () = assert!(core::mem::size_of::<Event>() == EVENT_SIZE);
const _: () = assert!(core::mem::offset_of!(Event, tsc) == 0);
const _: () = assert!(core::mem::offset_of!(Event, seq) == 8);
const _: () = assert!(core::mem::offset_of!(Event, cpu) == 12);
const _: () = assert!(core::mem::offset_of!(Event, id) == 14);
const _: () = assert!(core::mem::offset_of!(Event, a) == 16);
const _: () = assert!(core::mem::offset_of!(Event, b) == 20);
const _: () = assert!(core::mem::offset_of!(Event, c) == 24);
const _: () = assert!(core::mem::offset_of!(Event, reserved) == 28);

/// A per-CPU overwrite ring of [`Event`] records.
///
/// `TraceRing` is `Sync` because each CPU writes only its own ring and readers
/// use the sequence protocol above. The writer exclusivity is enforced by the
/// kernel's ownership of the ring array, not by a lock.
pub struct TraceRing {
    events: UnsafeCell<[Event; RING_CAPACITY]>,
    next: AtomicU64,
}

// SAFETY: one CPU writes its own ring; readers only copy records and validate
// the published sequence. The body is written through raw pointers with
// volatile accesses and no Rust reference aliases a record across the write.
unsafe impl Sync for TraceRing {}

impl TraceRing {
    /// An empty ring. Usable in a `const` initialiser.
    pub const fn new() -> Self {
        Self {
            events: UnsafeCell::new([Event::EMPTY; RING_CAPACITY]),
            next: AtomicU64::new(0),
        }
    }

    /// Number of records ever written to this ring (including overwritten
    /// ones). Readers subtract [`RING_CAPACITY`] to find the oldest survivor.
    pub fn written(&self) -> u64 {
        self.next.load(Ordering::Acquire)
    }

    /// Whether the ring has never been written.
    pub fn is_empty(&self) -> bool {
        self.written() == 0
    }

    /// Append one record, overwriting the oldest slot when the ring is full.
    ///
    /// Returns the sequence number assigned to the record. This is the only
    /// writer entry point, so no two writers ever touch the same ring.
    pub fn record(&self, tsc: u64, cpu: u16, id: EventId, args: [u32; 3]) -> u64 {
        let sequence = self.next.fetch_add(1, Ordering::Relaxed);
        let slot = (sequence as usize) & (RING_CAPACITY - 1);
        let expected = sequence.wrapping_add(1) as u32;
        // SAFETY: `slot` is masked to the ring length, and this CPU is the
        // sole writer of this ring. Volatile stores keep the compiler from
        // collapsing the field writes or lifting them past the final publish.
        unsafe {
            let base = self.events.get().cast::<Event>();
            let record = base.add(slot);
            core::ptr::write_volatile(core::ptr::addr_of_mut!((*record).seq), 0);
            core::ptr::write_volatile(core::ptr::addr_of_mut!((*record).tsc), tsc);
            core::ptr::write_volatile(core::ptr::addr_of_mut!((*record).cpu), cpu);
            core::ptr::write_volatile(core::ptr::addr_of_mut!((*record).id), id.raw());
            core::ptr::write_volatile(core::ptr::addr_of_mut!((*record).a), args[0]);
            core::ptr::write_volatile(core::ptr::addr_of_mut!((*record).b), args[1]);
            core::ptr::write_volatile(core::ptr::addr_of_mut!((*record).c), args[2]);
            core::ptr::write_volatile(core::ptr::addr_of_mut!((*record).reserved), 0);
            fence(Ordering::Release);
            core::ptr::write_volatile(core::ptr::addr_of_mut!((*record).seq), expected);
        }
        sequence
    }

    /// Copy the record written with `sequence`, or `None` when it has been
    /// overwritten or was caught mid-write.
    pub fn read(&self, sequence: u64) -> Option<Event> {
        let slot = (sequence as usize) & (RING_CAPACITY - 1);
        let expected = sequence.wrapping_add(1) as u32;
        // SAFETY: `slot` is in range; all reads are volatile because a writer
        // on another CPU may be updating the slot concurrently.
        let record = unsafe {
            let base = self.events.get().cast::<Event>();
            let source = base.add(slot);
            Event {
                tsc: core::ptr::read_volatile(core::ptr::addr_of!((*source).tsc)),
                seq: core::ptr::read_volatile(core::ptr::addr_of!((*source).seq)),
                cpu: core::ptr::read_volatile(core::ptr::addr_of!((*source).cpu)),
                id: core::ptr::read_volatile(core::ptr::addr_of!((*source).id)),
                a: core::ptr::read_volatile(core::ptr::addr_of!((*source).a)),
                b: core::ptr::read_volatile(core::ptr::addr_of!((*source).b)),
                c: core::ptr::read_volatile(core::ptr::addr_of!((*source).c)),
                reserved: core::ptr::read_volatile(core::ptr::addr_of!((*source).reserved)),
            }
        };
        if record.seq != expected {
            return None;
        }
        fence(Ordering::Acquire);
        // Re-check after the acquire fence: if the slot is being overwritten
        // the sequence will have changed to zero or to a newer value.
        // SAFETY: as above, the slot index is in range and volatile.
        let published = unsafe {
            let base = self.events.get().cast::<Event>();
            core::ptr::read_volatile(core::ptr::addr_of!((*base.add(slot)).seq))
        };
        (published == expected).then_some(record)
    }

    /// Walk the surviving records oldest-first.
    ///
    /// The callback is invoked once per plausible record. It may run on the
    /// panic path, so it must not allocate, take locks, or panic. `end` is
    /// sampled once; records appended while the walk runs are not visited.
    pub fn for_each<F: FnMut(&Event)>(&self, mut visit: F) {
        let end = self.written();
        let start = end.saturating_sub(RING_CAPACITY as u64);
        for sequence in start..end {
            if let Some(event) = self.read(sequence) {
                visit(&event);
            }
        }
    }

    /// Count the surviving records.
    pub fn len(&self) -> usize {
        let written = self.written();
        let mut count = 0usize;
        let start = written.saturating_sub(RING_CAPACITY as u64);
        for sequence in start..written {
            if self.read(sequence).is_some() {
                count += 1;
            }
        }
        count
    }

    /// Discard every record. The caller must ensure the ring has no concurrent
    /// writers (the kernel disables tracing before clearing).
    pub fn clear(&self) {
        let mut slot = 0usize;
        while slot < RING_CAPACITY {
            // SAFETY: the slot index is in the ring and the caller guarantees
            // exclusive access.
            unsafe {
                let base = self.events.get().cast::<Event>();
                core::ptr::write_volatile(base.add(slot), Event::EMPTY);
            }
            slot += 1;
        }
        self.next.store(0, Ordering::Release);
    }
}

impl Default for TraceRing {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_layout_is_thirty_two_bytes() {
        assert_eq!(core::mem::size_of::<Event>(), 32);
        assert_eq!(core::mem::align_of::<Event>(), 8);
    }

    #[test]
    fn record_and_read_back() {
        let ring = TraceRing::new();
        assert!(ring.is_empty());
        let sequence = ring.record(0x1122_3344_5566_7788, 3, EventId::new(7), [1, 2, 3]);
        let event = ring.read(sequence).expect("just written");
        assert_eq!(event.tsc, 0x1122_3344_5566_7788);
        assert_eq!(event.cpu, 3);
        assert_eq!(event.id, 7);
        assert_eq!([event.a, event.b, event.c], [1, 2, 3]);
        assert_eq!(event.seq, sequence as u32 + 1);
        assert_eq!(ring.len(), 1);
    }

    #[test]
    fn overwrite_keeps_the_newest_capacity_records() {
        let ring = TraceRing::new();
        let total = RING_CAPACITY as u64 + 17;
        for index in 0..total {
            ring.record(index, 0, EventId::new(1), [index as u32, 0, 0]);
        }
        assert_eq!(ring.written(), total);
        assert_eq!(ring.len(), RING_CAPACITY);
        // The first 17 originals have been overwritten.
        for sequence in 0..17 {
            assert!(ring.read(sequence).is_none(), "sequence {sequence}");
        }
        // The surviving window starts at `total - capacity`.
        for sequence in total - RING_CAPACITY as u64..total {
            assert!(ring.read(sequence).is_some(), "sequence {sequence}");
        }
        let mut visited = 0usize;
        let mut last = 0u32;
        ring.for_each(|event| {
            assert!(event.a >= last);
            last = event.a;
            visited += 1;
        });
        assert_eq!(visited, RING_CAPACITY);
    }

    #[test]
    fn clear_resets_the_ring() {
        let ring = TraceRing::new();
        ring.record(1, 0, EventId::new(2), [0; 3]);
        ring.clear();
        assert!(ring.is_empty());
        assert_eq!(ring.len(), 0);
        let sequence = ring.record(2, 1, EventId::new(3), [4, 5, 6]);
        assert_eq!(ring.read(sequence).unwrap().a, 4);
    }

    #[test]
    fn writer_sequence_is_monotonic() {
        let ring = TraceRing::new();
        for expected in 0..64u64 {
            assert_eq!(ring.record(expected, 0, EventId::new(1), [0; 3]), expected);
        }
    }

    proptest::proptest! {
        /// The surviving window always contains exactly the newest records,
        /// with the values the writer supplied.
        #[test]
        fn overwrite_model_matches_the_last_capacity(
            total in 1usize..(2 * RING_CAPACITY + 37),
        ) {
            let ring = TraceRing::new();
            for index in 0..total {
                ring.record(index as u64, (index % 8) as u16, EventId::new(3), [index as u32, 0, 0]);
            }
            let start = total.saturating_sub(RING_CAPACITY);
            let mut observed = 0usize;
            for sequence in start..total {
                let event = ring.read(sequence as u64).expect("surviving record");
                assert_eq!(event.a, sequence as u32);
                assert_eq!(event.cpu, (sequence % 8) as u16);
                observed += 1;
            }
            assert_eq!(observed, total - start);
        }
    }
}
