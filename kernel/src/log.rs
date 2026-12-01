//! Kernel logging sink.
//!
//! [`centaur_log`] provides the level filter and macros; this module plugs the
//! console in as the sink. Each record is wrapped in the level's ANSI colour,
//! so both a serial terminal and the framebuffer console show coloured output.
//!
//! The record is formatted once into a fixed stack buffer, copied into the
//! kernel log ring, and then handed to the console. Formatting once keeps the
//! ring and the visible output identical, and a bounded buffer means logging
//! cannot allocate on an early-boot or interrupt path.

use core::fmt::{self, Write};

use centaur_log::{format_record, Level};

use crate::{console, logring, time};

/// Register the console sink and start accepting log records.
pub fn init() {
    centaur_log::set_logger(sink);
}

/// The sink installed with [`centaur_log::set_logger`].
fn sink(level: Level, target: &str, args: core::fmt::Arguments<'_>) {
    let timestamp = time::uptime_us();
    let mut buffer = [0u8; 256];
    let mut writer = BufferWriter::new(&mut buffer);
    let _ = write!(writer, "\x1b[{}m", level.color_code());
    let _ = format_record(&mut writer, timestamp, level, target, args);
    let _ = writeln!(writer, "\x1b[0m");
    let text = writer.as_str();
    logring::push(text);
    console::with(|console| console.write_bytes(text.as_bytes()));
}

/// A `fmt::Write` sink over a fixed slice that truncates instead of failing.
struct BufferWriter<'a> {
    buffer: &'a mut [u8],
    len: usize,
}

impl<'a> BufferWriter<'a> {
    fn new(buffer: &'a mut [u8]) -> Self {
        Self { buffer, len: 0 }
    }

    fn as_str(&self) -> &str {
        // Only `write_str` appends, and it appends whole `&str` bytes, so the
        // prefix is always valid UTF-8. `unwrap_or` keeps a future bug from
        // panicking on the logging path.
        core::str::from_utf8(&self.buffer[..self.len]).unwrap_or("")
    }
}

impl fmt::Write for BufferWriter<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = self.buffer.len().saturating_sub(self.len);
        let bytes = text.as_bytes();
        let copy = room.min(bytes.len());
        if copy != 0 {
            self.buffer[self.len..self.len + copy].copy_from_slice(&bytes[..copy]);
            self.len += copy;
        }
        Ok(())
    }
}
