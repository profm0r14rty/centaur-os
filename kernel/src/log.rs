//! Kernel logging sink.
//!
//! [`centaur_log`] provides the level filter and macros; this module plugs the
//! console in as the sink. Each record is wrapped in the level's ANSI colour,
//! so both a serial terminal and the framebuffer console show coloured output.

use core::fmt::Write;

use centaur_log::{format_record, Level};

use crate::{console, time};

/// Register the console sink and start accepting log records.
pub fn init() {
    centaur_log::set_logger(sink);
}

/// The sink installed with [`centaur_log::set_logger`].
fn sink(level: Level, target: &str, args: core::fmt::Arguments<'_>) {
    let timestamp = time::uptime_us();
    let _ = console::with(|console| {
        let _ = write!(console, "\x1b[{}m", level.color_code());
        let result = format_record(console, timestamp, level, target, args);
        let _ = writeln!(console, "\x1b[0m");
        result
    });
}
