//! `ctop`: a full-screen process and memory view.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use centaur_shell_core::value::{format_size, Value};
use centaurlib::{args, sys};

use crate::util;

fn process_rows() -> Vec<Vec<Value>> {
    let count = sys::process_count();
    let mut rows = Vec::new();
    let mut buffer = [0u8; 256];
    for index in 0..count.max(0) as u64 {
        let result = sys::process_info(index, &mut buffer);
        if result < 16 {
            continue;
        }
        let result = result as usize;
        let pid = u64::from_le_bytes([
            buffer[0], buffer[1], buffer[2], buffer[3], buffer[4], buffer[5], buffer[6], buffer[7],
        ]);
        let state = u32::from_le_bytes([buffer[8], buffer[9], buffer[10], buffer[11]]);
        let name_len =
            u32::from_le_bytes([buffer[12], buffer[13], buffer[14], buffer[15]]) as usize;
        let end = (16 + name_len).min(result).min(buffer.len());
        let name = core::str::from_utf8(&buffer[16..end]).unwrap_or("?");
        rows.push(alloc::vec![
            Value::Int(pid as i64),
            Value::Str(
                if state == centaur_abi::PROCESS_STATE_ZOMBIE {
                    "zombie"
                } else {
                    "running"
                }
                .to_string(),
            ),
            Value::Str(String::from(name)),
        ]);
    }
    rows
}

fn trace_summary() -> Option<String> {
    let handle = args::env_u64("CENTAUR_TRACE")?;
    let mut info = centaur_abi::TraceInfo::default();
    if sys::trace_info(handle, &mut info) < 0 {
        return None;
    }
    Some(format!(
        "hoofprint: enabled={} cpus={} records={} written={}",
        info.enabled, info.cpu_count, info.capacity, info.written
    ))
}

/// Entry point.
pub fn main() {
    util::maybe_help("ctop");
    let argv = util::args();
    let once = argv.iter().any(|argument| argument == "--once");
    let mut iterations = if once { 1u64 } else { 20u64 };
    let mut index = 1;
    while index < argv.len() {
        if argv[index] == "-n" {
            index += 1;
            iterations = argv
                .get(index)
                .and_then(|value| value.parse().ok())
                .unwrap_or(iterations);
        }
        index += 1;
    }
    let mut iteration = 0u64;
    while iterations == 0 || iteration < iterations {
        let rows = process_rows();
        if util::structured() {
            util::emit_rows(&["pid", "state", "name"], rows);
            return;
        }
        util::out("\x1b[2J\x1b[H");
        let memory = sys::memory_info();
        let uptime = sys::uptime_ns() / 1_000_000;
        util::out(&format!("centaur top    uptime {uptime} ms\n"));
        if let Some(memory) = memory {
            let used = memory.total_bytes.saturating_sub(memory.free_bytes);
            util::out(&format!(
                "memory {} used / {} total, {} free\n",
                format_size(used),
                format_size(memory.total_bytes),
                format_size(memory.free_bytes)
            ));
        }
        if let Some(summary) = trace_summary() {
            util::out(&summary);
            util::out("\n");
        }
        util::out("\n  PID STATE   NAME\n");
        for row in &rows {
            util::out(&format!(
                "{:>5} {:<7} {}\n",
                row[0].display(),
                row[1].display(),
                row[2].display()
            ));
        }
        util::out("\n(ctop -n N refreshes; --once prints one screen)\n");
        iteration += 1;
        if iterations != 0 && iteration >= iterations {
            break;
        }
        sys::sleep_ns(1_000_000_000);
    }
}
