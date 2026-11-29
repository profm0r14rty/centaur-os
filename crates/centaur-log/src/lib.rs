#![deny(missing_docs)]
//! Logging front-end for the Chiron kernel.
//!
//! This crate owns the parts of logging that are independent of the output
//! device: the level enum, the runtime level filter, the record formatter, and
//! the `error!`/`warn!`/`info!`/`debug!`/`trace!` macros. The kernel registers
//! a sink with [`set_logger`]; the sink writes the formatted record to the
//! console multiplexer.
//!
//! Records look like:
//!
//! ```text
//! [    0.000123] INFO  boot: CentaurOS / Chiron kernel booting
//! ```
//!
//! The timestamp is supplied by the caller (the kernel's time stub for now,
//! the TSC in a later phase), which keeps this crate testable on the host.

#![no_std]

use core::fmt;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

/// Severity of a log record, ordered from most to least severe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Level {
    /// A fatal or recoverable error that needs attention.
    Error = 1,
    /// A suspicious condition that does not stop the system.
    Warn = 2,
    /// Normal, noteworthy progress.
    Info = 3,
    /// Developer-oriented detail.
    Debug = 4,
    /// Very verbose tracing.
    Trace = 5,
}

impl Level {
    /// Upper-case name without padding.
    pub const fn as_str(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN",
            Level::Info => "INFO",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        }
    }

    /// Upper-case name padded to five columns for aligned log output.
    pub const fn as_padded_str(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        }
    }

    /// ANSI SGR foreground colour used by the console sink.
    pub const fn color_code(self) -> u8 {
        match self {
            Level::Error => 31,
            Level::Warn => 33,
            Level::Info => 32,
            Level::Debug => 36,
            Level::Trace => 35,
        }
    }

    /// Reconstruct a level from its raw numeric representation.
    ///
    /// Returns `None` for values outside `1..=5`.
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Level::Error),
            2 => Some(Level::Warn),
            3 => Some(Level::Info),
            4 => Some(Level::Debug),
            5 => Some(Level::Trace),
            _ => None,
        }
    }
}

/// The current maximum level; records more verbose than this are dropped.
static MAX_LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);

/// Set the runtime level filter.
pub fn set_max_level(level: Level) {
    MAX_LEVEL.store(level as u8, Ordering::Release);
}

/// Return the current runtime level filter.
pub fn max_level() -> Level {
    Level::from_u8(MAX_LEVEL.load(Ordering::Acquire)).unwrap_or(Level::Info)
}

/// Return `true` if a record at `level` passes `max`.
///
/// The comparison is pure and exposed for host testing of the filter policy.
pub const fn enabled_with(level: Level, max: Level) -> bool {
    (level as u8) <= (max as u8)
}

/// Return `true` if a record at `level` passes the current filter.
pub fn enabled(level: Level) -> bool {
    enabled_with(level, max_level())
}

/// Signature of the sink registered by the kernel.
///
/// The sink receives the level, the record target, and the already-formatted
/// message arguments. It is responsible for adding the timestamp and a
/// newline.
pub type LogFn = fn(Level, &str, fmt::Arguments<'_>);

/// Registered sink; `0` means "no sink".
static LOG_FN: AtomicUsize = AtomicUsize::new(0);

/// Register the kernel sink. Called exactly once during early boot.
pub fn set_logger(sink: LogFn) {
    LOG_FN.store(sink as usize, Ordering::Release);
}

/// Return the registered sink, if any.
fn logger() -> Option<LogFn> {
    let raw = LOG_FN.load(Ordering::Acquire);
    if raw == 0 {
        return None;
    }
    // SAFETY: `raw` was produced by `set_logger` from a `LogFn`, and function
    // pointers are pointer-sized on all targets this kernel supports.
    Some(unsafe { core::mem::transmute::<usize, LogFn>(raw) })
}

/// Emit one record through the registered sink, honouring the level filter.
///
/// This is the function the macros call; it is public so that kernel code can
/// log through a dynamic level if it ever needs to.
pub fn log(level: Level, target: &str, args: fmt::Arguments<'_>) {
    if !enabled(level) {
        return;
    }
    if let Some(sink) = logger() {
        sink(level, target, args);
    }
}

/// Format one record prefix and message into `out`.
///
/// The caller supplies the timestamp in microseconds. No newline is written;
/// the sink decides how to terminate and colour the line.
///
/// # Errors
///
/// Propagates any error from the underlying writer.
pub fn format_record<W: fmt::Write>(
    out: &mut W,
    timestamp_us: u64,
    level: Level,
    target: &str,
    args: fmt::Arguments<'_>,
) -> fmt::Result {
    let seconds = timestamp_us / 1_000_000;
    let micros = timestamp_us % 1_000_000;
    write!(
        out,
        "[{:>5}.{:06}] {:<5} {}: ",
        seconds,
        micros,
        level.as_str(),
        target
    )?;
    out.write_fmt(args)
}

/// Log at [`Level::Error`].
#[macro_export]
macro_rules! error {
    (target: $target:expr, $($arg:tt)+) => {
        $crate::log($crate::Level::Error, $target, format_args!($($arg)+))
    };
    ($($arg:tt)+) => {
        $crate::log($crate::Level::Error, module_path!(), format_args!($($arg)+))
    };
}

/// Log at [`Level::Warn`].
#[macro_export]
macro_rules! warn {
    (target: $target:expr, $($arg:tt)+) => {
        $crate::log($crate::Level::Warn, $target, format_args!($($arg)+))
    };
    ($($arg:tt)+) => {
        $crate::log($crate::Level::Warn, module_path!(), format_args!($($arg)+))
    };
}

/// Log at [`Level::Info`].
#[macro_export]
macro_rules! info {
    (target: $target:expr, $($arg:tt)+) => {
        $crate::log($crate::Level::Info, $target, format_args!($($arg)+))
    };
    ($($arg:tt)+) => {
        $crate::log($crate::Level::Info, module_path!(), format_args!($($arg)+))
    };
}

/// Log at [`Level::Debug`].
#[macro_export]
macro_rules! debug {
    (target: $target:expr, $($arg:tt)+) => {
        $crate::log($crate::Level::Debug, $target, format_args!($($arg)+))
    };
    ($($arg:tt)+) => {
        $crate::log($crate::Level::Debug, module_path!(), format_args!($($arg)+))
    };
}

/// Log at [`Level::Trace`].
#[macro_export]
macro_rules! trace {
    (target: $target:expr, $($arg:tt)+) => {
        $crate::log($crate::Level::Trace, $target, format_args!($($arg)+))
    };
    ($($arg:tt)+) => {
        $crate::log($crate::Level::Trace, module_path!(), format_args!($($arg)+))
    };
}

#[cfg(test)]
mod tests {
    use super::{enabled_with, format_record, Level};
    use core::fmt::Write;

    /// A tiny `fmt::Write` target backed by a fixed buffer.
    struct Buffer {
        bytes: [u8; 128],
        len: usize,
    }

    impl Buffer {
        fn new() -> Self {
            Self {
                bytes: [0; 128],
                len: 0,
            }
        }

        fn as_str(&self) -> &str {
            core::str::from_utf8(&self.bytes[..self.len]).expect("formatter emitted valid UTF-8")
        }
    }

    impl Write for Buffer {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let end = self.len.checked_add(s.len()).ok_or(core::fmt::Error)?;
            if end > self.bytes.len() {
                return Err(core::fmt::Error);
            }
            self.bytes[self.len..end].copy_from_slice(s.as_bytes());
            self.len = end;
            Ok(())
        }
    }

    #[test]
    fn level_ordering_matches_severity() {
        assert!(Level::Error < Level::Warn);
        assert!(Level::Warn < Level::Info);
        assert!(Level::Info < Level::Debug);
        assert!(Level::Debug < Level::Trace);
    }

    #[test]
    fn filter_policy_is_inclusive() {
        assert!(enabled_with(Level::Error, Level::Info));
        assert!(enabled_with(Level::Info, Level::Info));
        assert!(!enabled_with(Level::Debug, Level::Info));
        assert!(enabled_with(Level::Trace, Level::Trace));
    }

    #[test]
    fn padded_names_are_five_columns() {
        for level in [
            Level::Error,
            Level::Warn,
            Level::Info,
            Level::Debug,
            Level::Trace,
        ] {
            assert_eq!(level.as_padded_str().len(), 5);
            assert!(level.as_str().len() <= 5);
        }
    }

    #[test]
    fn record_format_matches_specification() {
        let mut buffer = Buffer::new();
        format_record(
            &mut buffer,
            123,
            Level::Info,
            "mm",
            format_args!("hello {}", 42),
        )
        .expect("buffer is large enough");
        assert_eq!(buffer.as_str(), "[    0.000123] INFO  mm: hello 42");
    }

    #[test]
    fn record_format_handles_large_timestamps() {
        let mut buffer = Buffer::new();
        format_record(
            &mut buffer,
            3_661_000_001,
            Level::Error,
            "panic",
            format_args!("boom"),
        )
        .expect("buffer is large enough");
        assert_eq!(buffer.as_str(), "[ 3661.000001] ERROR panic: boom");
    }

    #[test]
    fn level_round_trips_through_u8() {
        for value in 1..=5 {
            let level = Level::from_u8(value).expect("valid level");
            assert_eq!(level as u8, value);
        }
        assert_eq!(Level::from_u8(0), None);
        assert_eq!(Level::from_u8(6), None);
    }
}
