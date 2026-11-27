//! Console and log output.
//!
//! A program spawned by init receives a log-channel endpoint in `CENTAUR_LOG`.
//! When present, formatted output is sent there and the log service forwards it
//! to the kernel console; otherwise output goes straight to the debug console.
//! The routing decision is made once at startup.

use core::fmt::{self, Write};

use alloc::vec::Vec;

use crate::args;
use crate::sync::SpinLock;
use crate::sys;

/// Longest single log message; larger output is split.
const CHUNK: usize = 2048;

static LOG_HANDLE: SpinLock<Option<u64>> = SpinLock::new(None);
static OUTPUT_LOCK: SpinLock<()> = SpinLock::new(());

/// Initialise output routing from the environment.
pub fn init() {
    if let Some(handle) = args::env_u64("CENTAUR_LOG") {
        *LOG_HANDLE.lock() = Some(handle);
    }
}

/// Write raw bytes to the configured output.
pub fn write_bytes(bytes: &[u8]) {
    let _guard = OUTPUT_LOCK.lock();
    let handle = *LOG_HANDLE.lock();
    match handle {
        Some(handle) => {
            for chunk in bytes.chunks(CHUNK) {
                let _ = sys::channel_send(handle, chunk, &[], 0);
            }
        }
        None => {
            let _ = sys::debug_write(bytes);
        }
    }
}

/// A `fmt::Write` sink that forwards to [`write_bytes`].
pub struct Console;

impl Write for Console {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        write_bytes(text.as_bytes());
        Ok(())
    }
}

/// Write formatted output to the console or log service.
///
/// The whole formatted line is buffered and sent in one syscall (or one channel
/// message) so kernel log lines cannot interleave in the middle of a marker.
pub fn print_args(args: fmt::Arguments<'_>) {
    let mut buffer = OutputBuffer::new();
    let _ = buffer.write_fmt(args);
    buffer.flush();
}

/// A small stack buffer that flushes whole syscalls.
struct OutputBuffer {
    bytes: [u8; 2048],
    len: usize,
}

impl OutputBuffer {
    fn new() -> Self {
        Self {
            bytes: [0u8; 2048],
            len: 0,
        }
    }

    fn flush(&mut self) {
        if self.len > 0 {
            write_bytes(&self.bytes[..self.len]);
            self.len = 0;
        }
    }
}

impl Write for OutputBuffer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let mut remaining = text.as_bytes();
        while !remaining.is_empty() {
            let space = self.bytes.len() - self.len;
            if space == 0 {
                self.flush();
                continue;
            }
            let count = space.min(remaining.len());
            self.bytes[self.len..self.len + count].copy_from_slice(&remaining[..count]);
            self.len += count;
            remaining = &remaining[count..];
        }
        Ok(())
    }
}

/// Write formatted output to stdout-like output.
pub fn print(text: &str) {
    write_bytes(text.as_bytes());
}

/// Print a formatted line to the console.
#[macro_export]
macro_rules! println {
    () => { $crate::io::print_args(format_args!("\n")) };
    ($($arg:tt)*) => {
        $crate::io::print_args(format_args!("{}\n", format_args!($($arg)*)))
    };
}

/// Read a whole file and return it as bytes, for utilities.
pub fn read_file(path: &str) -> crate::Result<Vec<u8>> {
    let file = crate::fs::open(path)?;
    file.read_to_end(1 << 20)
}
