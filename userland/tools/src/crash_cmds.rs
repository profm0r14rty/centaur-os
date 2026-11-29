//! `crashlog`: display the previous boot's flight-recorder record.
//!
//! The record is not a filesystem file. The kernel reserves a few blocks at
//! the end of the block device and writes a text report there from the panic
//! path; this tool asks the kernel for those bytes through the capability-gated
//! `CrashRead` system call.

use centaur_abi::KIND_TRACE;
use centaurlib::{print_args, println, sys};

/// Find the trace capability handle (same discovery rule as `trace`).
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

/// Entry point.
pub fn main() {
    let Some(handle) = handle() else {
        println!("crashlog: no trace capability (CENTAUR_TRACE unset)");
        return;
    };
    let mut buffer = [0u8; 16 * 1024];
    let count = sys::crash_read(handle, &mut buffer);
    if count < 0 {
        println!("crashlog: read failed error={count}");
        return;
    }
    let count = count as usize;
    if count == 0 {
        println!("crashlog: no crash record");
        return;
    }
    match core::str::from_utf8(&buffer[..count]) {
        Ok(text) => {
            println!("crashlog: record bytes={count}");
            print_args(format_args!("{text}"));
        }
        Err(_) => {
            // A corrupt record still gets a marker so a test fails loudly rather
            // than silently passing.
            println!("crashlog: record is not valid UTF-8 bytes={count}");
        }
    }
}
