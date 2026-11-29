//! `trace`: the userland front-end to Hoofprint.
//!
//! ```text
//! trace on
//! trace off
//! trace dump [--limit N]
//! trace dump --chrome [--limit N]
//! trace top [--limit N]
//! trace info
//! trace clear
//! ```
//!
//! The tool needs a `Trace` capability. It first looks at `CENTAUR_TRACE` (the
//! handle a parent passed in) and otherwise scans the handle table for the
//! first object of kind `KIND_TRACE`. Scanning is safe: the kernel returns an
//! errno for every unopened slot.

use alloc::string::String;
use alloc::vec::Vec;

use centaur_abi::{TraceEvent, TraceInfo, TraceName, KIND_TRACE};
use centaurlib::{println, sys};

use crate::util;

/// Find the trace capability handle.
fn handle() -> Option<u64> {
    if let Some(handle) = centaurlib::args::env_u64("CENTAUR_TRACE") {
        let info = sys::cap_info(handle);
        if info >= 0 && (info as u32) == KIND_TRACE {
            return Some(handle);
        }
    }
    for candidate in 0..64u64 {
        let info = sys::cap_info(candidate);
        if info >= 0 && (info as u32) == KIND_TRACE {
            return Some(candidate);
        }
    }
    None
}

/// One coherent snapshot of the rings and the name table.
struct Snapshot {
    info: TraceInfo,
    events: Vec<TraceEvent>,
    names: Vec<TraceName>,
}

impl Snapshot {
    fn fetch(handle: u64) -> Option<Self> {
        let mut info = TraceInfo::default();
        if sys::trace_info(handle, &mut info) < 0 {
            return None;
        }
        let capacity = (info.cpu_count as usize)
            .saturating_mul(info.capacity as usize)
            .max(1);
        let mut events = alloc::vec![TraceEvent::default(); capacity];
        let count = sys::trace_dump(handle, &mut events);
        if count < 0 {
            return None;
        }
        events.truncate(count as usize);
        events.sort_unstable_by_key(|event| event.tsc);

        let mut names = alloc::vec![TraceName::default(); 64];
        let total = sys::trace_names(handle, &mut names);
        if total >= 0 {
            names.truncate((total as usize).min(names.len()));
        } else {
            names.clear();
        }
        Some(Self {
            info,
            events,
            names,
        })
    }

    fn name(&self, id: u16) -> &str {
        self.names
            .iter()
            .find(|entry| entry.id == u32::from(id))
            .and_then(|entry| {
                core::str::from_utf8(&entry.name[..(entry.len as usize).min(entry.name.len())]).ok()
            })
            .unwrap_or("unknown")
    }
}

/// Parse `--limit N` from the argument list, defaulting to `default`.
fn limit(argv: &[String], default: usize) -> usize {
    let mut index = 0;
    while index + 1 < argv.len() {
        if argv[index] == "--limit" {
            return argv[index + 1].parse().unwrap_or(default);
        }
        index += 1;
    }
    default
}

/// Entry point.
pub fn main() {
    let argv = util::args();
    let Some(handle) = handle() else {
        println!("trace: no trace capability (CENTAUR_TRACE unset)");
        return;
    };
    let command = argv.get(1).map(String::as_str).unwrap_or("info");
    match command {
        "on" => match sys::trace_on(handle) {
            previous if previous >= 0 => println!("trace: enabled previous={previous}"),
            error => println!("trace: on failed error={error}"),
        },
        "off" => match sys::trace_off(handle) {
            previous if previous >= 0 => println!("trace: disabled previous={previous}"),
            error => println!("trace: off failed error={error}"),
        },
        "clear" => {
            let result = sys::trace_clear(handle);
            println!("trace: clear result={result}");
        }
        "info" => {
            let mut info = TraceInfo::default();
            let result = sys::trace_info(handle, &mut info);
            if result < 0 {
                println!("trace: info failed error={result}");
                return;
            }
            println!(
                "trace: enabled={} cpus={} capacity={} names={} tsc_hz={} written={}",
                info.enabled,
                info.cpu_count,
                info.capacity,
                info.event_count,
                info.tsc_hz,
                info.written
            );
        }
        "dump" => dump(handle, &argv),
        "top" => top(handle, &argv),
        other => println!("trace: unknown command '{other}' (on|off|dump|top|info|clear)"),
    }
}

/// Print the records as a text table or as Chrome trace JSON.
fn dump(handle: u64, argv: &[String]) {
    let Some(snapshot) = Snapshot::fetch(handle) else {
        println!("trace: dump failed");
        return;
    };
    let count = limit(argv, snapshot.events.len());
    let events = &snapshot.events[snapshot.events.len().saturating_sub(count)..];
    if argv.iter().any(|argument| argument == "--chrome") {
        let mut json = String::new();
        let native: Vec<centaur_trace::Event> = events
            .iter()
            .map(|event| centaur_trace::Event {
                tsc: event.tsc,
                seq: event.seq,
                cpu: event.cpu,
                id: event.id,
                a: event.a,
                b: event.b,
                c: event.c,
                reserved: 0,
            })
            .collect();
        if centaur_trace::write_chrome_json(&mut json, &native, snapshot.info.tsc_hz).is_err() {
            println!("trace: JSON encoding failed");
            return;
        }
        // Serial output can interleave with kernel log lines between writes.
        // Hex-encode short lines so the host can reassemble the document
        // without guessing which bytes belong to the JSON.
        println!("CHROME_TRACE_BEGIN");
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for chunk in json.as_bytes().chunks(768) {
            let mut line = String::with_capacity(chunk.len() * 2 + 11);
            line.push_str("CHROME_HEX ");
            for byte in chunk {
                line.push(char::from(HEX[(byte >> 4) as usize]));
                line.push(char::from(HEX[(byte & 0xF) as usize]));
            }
            println!("{line}");
        }
        println!("CHROME_TRACE_END events={}", events.len());
        return;
    }
    println!("HOOFPRINT_TRACE_BEGIN events={}", events.len());
    for event in events {
        println!(
            "trace {} cpu={} id={} name={} a={:#x} b={:#x} c={:#x}",
            event.tsc,
            event.cpu,
            event.id,
            snapshot.name(event.id),
            event.a,
            event.b,
            event.c,
        );
    }
    println!("HOOFPRINT_TRACE_END events={}", events.len());
}

/// Print event counts, most frequent first.
fn top(handle: u64, argv: &[String]) {
    let Some(snapshot) = Snapshot::fetch(handle) else {
        println!("trace: dump failed");
        return;
    };
    let mut counts: Vec<(u16, u64)> = Vec::new();
    for event in &snapshot.events {
        match counts.iter_mut().find(|(id, _)| *id == event.id) {
            Some((_, count)) => *count += 1,
            None => counts.push((event.id, 1)),
        }
    }
    counts.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
    let count = limit(argv, counts.len());
    println!("HOOFPRINT_TOP_BEGIN events={}", snapshot.events.len());
    for (id, hits) in counts.iter().take(count) {
        println!("top {} count={} name={}", id, hits, snapshot.name(*id));
    }
    println!("HOOFPRINT_TOP_END");
}
