//! Hoofprint tracing glue for the Chiron kernel.
//!
//! The pure ring and Chrome-encoder logic lives in the [`centaur_trace`] crate.
//! This module supplies the two things the crate deliberately does not know:
//! the per-CPU ring array and the machine-specific timestamp/CPU hooks.
//!
//! # Cost when disabled
//!
//! The [`trace!`] macro performs one relaxed atomic load and one predictable
//! branch. Everything else — `RDTSC`, the CPU index lookup, the ring append —
//! is behind that branch. [`disabled_probe`] exposes exactly that branch so the
//! benchmark can measure it.
//!
//! # Re-entrancy
//!
//! Recording never allocates, formats, or takes a lock. A timer interrupt may
//! interleave with a syscall that is recording; the sequence protocol in
//! [`centaur_trace::TraceRing`] rejects a torn record rather than blocking the
//! interrupt. Panic dumping runs with interrupts disabled on every CPU.

use core::sync::atomic::{AtomicBool, Ordering};

use centaur_cpu::TrapFrame;
use centaur_trace::events::{self, EventMeta};
use centaur_trace::{Event, EventId, TraceRing, RING_CAPACITY};

use crate::{cpu, percpu, timer};

/// Maximum records copied out in one `trace_ctl` dump. The tool allocates
/// `capacity * cpu_count` records; this bound keeps a malicious buffer size
/// from turning into an unbounded kernel loop.
pub const MAX_DUMP_EVENTS: usize = RING_CAPACITY * percpu::MAX_CPUS;

/// One ring per CPU. `TraceRing` is `Sync`; each CPU owns its writer.
static RINGS: [TraceRing; percpu::MAX_CPUS] = [const { TraceRing::new() }; percpu::MAX_CPUS];

/// Global recording switch. Read once per trace point.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Initialise tracing from the kernel command line.
///
/// `trace` (or `hoofprint`) enables recording at boot; the trace tool can turn
/// it on later through `trace_ctl`. The `qtest-bootprofile` build enables it
/// unconditionally so `xtask` can count events over the whole boot.
pub fn init(cmdline: &str) -> bool {
    let enable = cfg!(feature = "qtest-bootprofile")
        || cmdline
            .split_ascii_whitespace()
            .any(|word| word == "trace" || word == "hoofprint");
    ENABLED.store(enable, Ordering::Release);
    if enable {
        record_now(events::TRACE_ON, [1, 0, 0]);
    }
    enable
}

/// Whether recording is enabled. This is the entire disabled-path cost.
#[inline(always)]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Append a record without re-checking the switch.
///
/// Used behind the macro's branch and by the tracing control path itself.
#[inline]
pub fn record_now(id: EventId, args: [u32; 3]) {
    let tsc = cpu::rdtsc();
    let index = percpu::cpu_index() as usize;
    if let Some(ring) = RINGS.get(index) {
        ring.record(tsc, index as u16, id, args);
    }
}

/// The exact disabled-path instruction sequence: one load and one branch.
///
/// The benchmark compiles this monomorphised loop and counts cycles per
/// iteration. It is not used on any functional path.
#[allow(dead_code)] // called by the qtest-bench boot profile
#[inline(never)]
pub fn disabled_probe(iterations: u64) -> u64 {
    let start = cpu::rdtsc();
    let mut index = 0u64;
    while index < iterations {
        if ENABLED.load(Ordering::Relaxed) {
            record_now(events::SYSCALL_ENTER, [0, 0, 0]);
        }
        index += 1;
    }
    cpu::rdtsc().wrapping_sub(start)
}

/// The enabled-path cost: record every iteration.
#[allow(dead_code)] // called by the qtest-bench boot profile
#[inline(never)]
pub fn enabled_probe(iterations: u64) -> u64 {
    let start = cpu::rdtsc();
    let mut index = 0u64;
    while index < iterations {
        record_now(events::SYSCALL_ENTER, [index as u32, 0, 0]);
        index += 1;
    }
    cpu::rdtsc().wrapping_sub(start)
}

/// Enable recording and emit a marker. Returns the previous state.
pub fn enable() -> bool {
    let previous = ENABLED.swap(true, Ordering::AcqRel);
    record_now(events::TRACE_ON, [u32::from(previous), 0, 0]);
    previous
}

/// Disable recording and emit a marker. Returns the previous state.
pub fn disable() -> bool {
    if ENABLED.load(Ordering::Acquire) {
        record_now(events::TRACE_OFF, [1, 0, 0]);
    }
    ENABLED.swap(false, Ordering::AcqRel)
}

/// Disable recording and discard every record.
pub fn clear() {
    ENABLED.store(false, Ordering::Release);
    for ring in RINGS.iter() {
        ring.clear();
    }
}

/// Total records written across all CPUs (including overwritten ones).
pub fn written_total() -> u64 {
    RINGS.iter().map(TraceRing::written).sum()
}

/// Number of CPUs currently online.
fn cpu_count() -> u32 {
    crate::smp::online_count().max(1)
}

/// Copy one record into the ABI form.
fn abi_event(event: &Event) -> centaur_abi::TraceEvent {
    centaur_abi::TraceEvent {
        tsc: event.tsc,
        seq: event.seq,
        cpu: event.cpu,
        id: event.id,
        a: event.a,
        b: event.b,
        c: event.c,
        reserved: 0,
    }
}

/// Fill a [`centaur_abi::TraceInfo`].
pub fn info() -> centaur_abi::TraceInfo {
    centaur_abi::TraceInfo {
        enabled: u32::from(enabled()),
        cpu_count: cpu_count(),
        capacity: RING_CAPACITY as u32,
        event_count: event_name_count(),
        tsc_hz: timer::tsc_hz(),
        written: written_total(),
    }
}

/// Number of registered event names.
fn event_name_count() -> u32 {
    let mut count = 0u32;
    for_each_name(|_, _| count += 1);
    count
}

/// Return the `limit` most frequent event ids and their counts.
///
/// Uses a fixed stack array (at most 32 ids), so it is safe from the boot
/// profiler. Unknown ids beyond the table are folded into the last slot.
#[allow(dead_code)] // consumed by the qtest-bootprofile build
pub fn top_counts<const N: usize>() -> [(u16, u64); N] {
    let mut counts = [(0u16, 0u64); N];
    for_each_event(MAX_DUMP_EVENTS, |event| {
        let mut placed = false;
        let mut empty = N;
        for (slot, entry) in counts.iter_mut().enumerate() {
            if entry.0 == event.id {
                entry.1 += 1;
                placed = true;
                break;
            }
            if entry.1 == 0 && empty == N {
                empty = slot;
            }
        }
        if !placed && empty < N {
            counts[empty] = (event.id, 1);
        }
    });
    // Insertion sort, descending by count.
    for index in 1..N {
        let value = counts[index];
        let mut cursor = index;
        while cursor > 0 && counts[cursor - 1].1 < value.1 {
            counts[cursor] = counts[cursor - 1];
            cursor -= 1;
        }
        counts[cursor] = value;
    }
    counts
}

/// Iterate the registered names from the `.hoofprint` section.
///
/// The linker script exports the section bounds. Every entry is a
/// [`EventMeta`]; the bounds are 8-byte aligned by the script.
pub fn for_each_name<F: FnMut(u16, &'static str)>(mut visit: F) {
    extern "C" {
        static __hoofprint_start: u8;
        static __hoofprint_end: u8;
    }
    // SAFETY: the linker script lays out a contiguous array of `EventMeta` in
    // `.hoofprint` and exports exact bounds. The section is read-only and lives
    // for the kernel's lifetime.
    let start = core::ptr::addr_of!(__hoofprint_start) as *const EventMeta;
    let end = core::ptr::addr_of!(__hoofprint_end) as *const EventMeta;
    let count = ((end as usize).saturating_sub(start as usize)) / core::mem::size_of::<EventMeta>();
    for index in 0..count {
        // SAFETY: `index` is within the section's entry count.
        let entry = unsafe { &*start.add(index) };
        visit(entry.id, entry.name);
    }
}

/// Resolve an event id to its name for a crash dump.
pub fn name_of(id: u16) -> &'static str {
    events::name_of(id).unwrap_or("unknown")
}

/// Visit every surviving record, CPU by CPU, oldest first per CPU.
///
/// The visitor runs with no locks held and must not allocate: the panic dump
/// uses the same iterator. The global order is not timestamp order; the trace
/// tool sorts. `limit` bounds the number of records visited.
pub fn for_each_event<F: FnMut(&Event)>(limit: usize, mut visit: F) -> usize {
    let cpus = (cpu_count() as usize).min(percpu::MAX_CPUS);
    let mut visited = 0usize;
    'outer: for ring in RINGS.iter().take(cpus) {
        let end = ring.written();
        let start = end.saturating_sub(RING_CAPACITY as u64);
        for sequence in start..end {
            let Some(event) = ring.read(sequence) else {
                continue;
            };
            if visited >= limit {
                break 'outer;
            }
            visit(&event);
            visited += 1;
        }
    }
    visited
}

/// Copy surviving records into a kernel buffer in ABI form.
///
/// Returns the number of records written, or `None` when `capacity` is too
/// small for every surviving record. The syscall layer validates and copies the
/// buffer to user memory.
pub fn dump_into(buffer: &mut [centaur_abi::TraceEvent]) -> Option<usize> {
    let mut written = 0usize;
    let mut overflow = false;
    let capacity = buffer.len();
    for_each_event(MAX_DUMP_EVENTS, |event| {
        if written < capacity {
            buffer[written] = abi_event(event);
            written += 1;
        } else {
            overflow = true;
        }
    });
    (!overflow).then_some(written)
}

/// Fill `buffer` with name entries. Returns the number of entries that would
/// be needed (which may exceed `buffer.len()`).
pub fn names_into(buffer: &mut [centaur_abi::TraceName]) -> usize {
    let mut total = 0usize;
    for_each_name(|id, name| {
        if total < buffer.len() {
            let mut entry = centaur_abi::TraceName {
                id: u32::from(id),
                len: name.len().min(entry_name_capacity()) as u32,
                name: [0; 32],
            };
            let length = entry.len as usize;
            entry.name[..length].copy_from_slice(&name.as_bytes()[..length]);
            buffer[total] = entry;
        }
        total += 1;
    });
    total
}

/// Usable bytes in a [`centaur_abi::TraceName`] name field.
const fn entry_name_capacity() -> usize {
    32
}

/// Emit a compact panic-time dump through `write`.
///
/// No allocation and no locks: the caller supplies a `fmt::Write` that talks to
/// the console or to the preallocated crash buffer. Only the newest
/// [`PANIC_EVENTS_PER_CPU`] records per CPU are printed.
pub fn dump_panic<W: core::fmt::Write>(out: &mut W, per_cpu: usize) -> core::fmt::Result {
    let cpus = (cpu_count() as usize).min(percpu::MAX_CPUS);
    writeln!(out, "HOOFPRINT: last events (flight recorder)")?;
    for (index, ring) in RINGS.iter().take(cpus).enumerate() {
        let end = ring.written();
        let start = end.saturating_sub(RING_CAPACITY as u64);
        let newest = end.saturating_sub(per_cpu as u64).max(start);
        let mut printed = 0usize;
        for sequence in newest..end {
            let Some(event) = ring.read(sequence) else {
                continue;
            };
            writeln!(
                out,
                "  cpu={} id={} name={} tsc={} a={:#x} b={:#x} c={:#x}",
                index,
                event.id,
                name_of(event.id),
                event.tsc,
                event.a,
                event.b,
                event.c,
            )?;
            printed += 1;
        }
        if printed == 0 {
            writeln!(out, "  cpu={index} <no events>")?;
        }
    }
    Ok(())
}

/// Emit one trace point for a trap frame.
pub fn trace_trap(vector: u8, frame: &TrapFrame) {
    if enabled() {
        record_now(
            events::IRQ,
            [u32::from(vector), frame.error as u32, frame.cs as u32],
        );
    }
}

/// A trace point macro with a compile-time event id.
///
/// ```ignore
/// trace!(events::SYSCALL_ENTER, number, arg0, thread);
/// ```
///
/// The three arguments are truncated to 32 bits. The macro has one atomic load
/// and one predictable branch on the disabled path; nothing else runs.
macro_rules! trace {
    ($id:expr, $a:expr, $b:expr, $c:expr) => {{
        if $crate::hoofprint::enabled() {
            $crate::hoofprint::record_now($id, [$a as u32, $b as u32, $c as u32]);
        }
    }};
}

pub(crate) use trace;
