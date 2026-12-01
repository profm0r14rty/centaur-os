//! Process input and output streams.
//!
//! A program spawned by init receives a log-channel endpoint in `CENTAUR_LOG`.
//! With pipes, a parent may instead pass `CENTAUR_STDIN`, `CENTAUR_STDOUT`, and
//! `CENTAUR_STDERR` as capability indices. Output routing is chosen once at
//! startup:
//!
//! - stdout: `CENTAUR_STDOUT` pipe, else the log service, else the debug console;
//! - stderr: `CENTAUR_STDERR` pipe, else the log service, else the debug console;
//! - stdin: `CENTAUR_STDIN` pipe, else an immediate end-of-stream.
//!
//! Pipe output negotiates raw or structured mode on the first byte. `emit`
//! writes typed frames; `println!` writes raw text. Mixing them is `EPROTO`.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::{self, Write};

use centaur_value::Value;
use centaur_wire::{Mode, WireError, MODE_RAW, MODE_STRUCTURED};

use crate::args;
use crate::error::{Error, Result};
use crate::stream::{write_all, StreamReader, MAX_VALUES};
use crate::sync::SpinLock;
use crate::sys;

/// Longest single log message; larger output is split.
const CHUNK: usize = 2048;

static LOG_HANDLE: SpinLock<Option<u64>> = SpinLock::new(None);
static OUTPUT_LOCK: SpinLock<()> = SpinLock::new(());
static STDERR_LOCK: SpinLock<()> = SpinLock::new(());

/// One routed output stream.
struct OutputState {
    handle: Option<u64>,
    mode: Option<Mode>,
}

static STDOUT_STATE: SpinLock<OutputState> = SpinLock::new(OutputState {
    handle: None,
    mode: None,
});
static STDERR_STATE: SpinLock<OutputState> = SpinLock::new(OutputState {
    handle: None,
    mode: None,
});
static STDIN_STATE: SpinLock<Option<StreamReader>> = SpinLock::new(None);

/// Initialise output routing and the stdin reader from the environment.
pub fn init() {
    *LOG_HANDLE.lock() = args::env_u64("CENTAUR_LOG");
    STDOUT_STATE.lock().handle = args::env_u64("CENTAUR_STDOUT");
    STDERR_STATE.lock().handle = args::env_u64("CENTAUR_STDERR");
    let stdin = match args::env_u64("CENTAUR_STDIN") {
        Some(handle) => StreamReader::new(handle),
        None => StreamReader::empty(),
    };
    *STDIN_STATE.lock() = Some(stdin);
}

/// Write to the log channel or the debug console.
fn write_sink(bytes: &[u8]) {
    match *LOG_HANDLE.lock() {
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

/// Write raw bytes to stdout, negotiating raw mode on a pipe.
fn write_stdout_locked(bytes: &[u8]) -> Result<()> {
    let mut state = STDOUT_STATE.lock();
    let Some(handle) = state.handle else {
        drop(state);
        write_sink(bytes);
        return Ok(());
    };
    if state.mode.is_none() {
        write_all(handle, &[MODE_RAW])?;
        state.mode = Some(Mode::Raw);
    }
    if state.mode != Some(Mode::Raw) {
        return Err(Error::EPROTO);
    }
    write_all(handle, bytes)
}

/// Write raw bytes to stdout.
pub fn write_bytes(bytes: &[u8]) {
    let _guard = OUTPUT_LOCK.lock();
    let _ = write_stdout_locked(bytes);
}

/// Write raw bytes to stderr. This sink is never structured.
pub fn write_stderr_bytes(bytes: &[u8]) {
    let _guard = STDERR_LOCK.lock();
    let mut state = STDERR_STATE.lock();
    let Some(handle) = state.handle else {
        drop(state);
        write_sink(bytes);
        return;
    };
    if state.mode.is_none() {
        let _ = write_all(handle, &[MODE_RAW]);
        state.mode = Some(Mode::Raw);
    }
    if state.mode == Some(Mode::Raw) {
        let _ = write_all(handle, bytes);
    }
}

/// Render a value for a terminal (no wire frame).
fn terminal_text(value: &Value) -> String {
    let mut text = match value {
        Value::Table(table) => centaur_value::render_table(table, false),
        other => other.display(),
    };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// Emit one typed value on stdout.
///
/// On a pipe this writes a structured frame; on a terminal it renders text.
pub fn emit(value: &Value) -> Result<()> {
    let _guard = OUTPUT_LOCK.lock();
    let mut state = STDOUT_STATE.lock();
    let Some(handle) = state.handle else {
        drop(state);
        let text = terminal_text(value);
        write_sink(text.as_bytes());
        return Ok(());
    };
    if state.mode.is_none() {
        write_all(handle, &[MODE_STRUCTURED])?;
        state.mode = Some(Mode::Structured);
    }
    if state.mode != Some(Mode::Structured) {
        return Err(Error::EPROTO);
    }
    let frame = centaur_wire::encode_frame(value).map_err(|error| match error {
        WireError::TooLarge | WireError::TooDeep => Error::ERANGE,
        _ => Error::EINVAL,
    })?;
    write_all(handle, &frame)
}

/// stdout as a typed writer.
pub struct Stdout;

impl Stdout {
    /// Write raw bytes.
    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let _guard = OUTPUT_LOCK.lock();
        write_stdout_locked(bytes)
    }

    /// Emit one typed value.
    pub fn emit(&mut self, value: &Value) -> Result<()> {
        emit(value)
    }
}

impl Write for Stdout {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.write(text.as_bytes()).map_err(|_| fmt::Error)
    }
}

/// stderr as a raw writer.
pub struct Stderr;

impl Stderr {
    /// Write raw bytes.
    pub fn write(&mut self, bytes: &[u8]) {
        write_stderr_bytes(bytes);
    }

    /// Render a value as text (stderr is never structured).
    pub fn emit(&mut self, value: &Value) -> Result<()> {
        let text = terminal_text(value);
        write_stderr_bytes(text.as_bytes());
        Ok(())
    }
}

impl Write for Stderr {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        write_stderr_bytes(text.as_bytes());
        Ok(())
    }
}

/// The stdout stream.
pub fn stdout() -> Stdout {
    Stdout
}

/// The stderr stream.
pub fn stderr() -> Stderr {
    Stderr
}

/// stdin as a buffered reader.
pub struct Stdin;

impl Stdin {
    fn with<R>(&mut self, read: impl FnOnce(&mut StreamReader) -> R) -> R {
        let mut guard = STDIN_STATE.lock();
        match guard.as_mut() {
            Some(state) => read(state),
            None => {
                let mut empty = StreamReader::empty();
                read(&mut empty)
            }
        }
    }

    /// The negotiated stream mode.
    pub fn mode(&mut self) -> Result<Mode> {
        self.with(|state| state.mode())
    }

    /// Read raw bytes.
    pub fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        self.with(|state| state.read(buffer))
    }

    /// Read raw bytes until EOF.
    pub fn read_to_end(&mut self, limit: usize) -> Result<Vec<u8>> {
        self.with(|state| state.read_to_end(limit))
    }

    /// Decode the next value.
    pub fn next_value(&mut self) -> Result<Option<Value>> {
        self.with(|state| state.next_value())
    }

    /// Collect values.
    pub fn values(&mut self, limit: usize) -> Result<Vec<Value>> {
        self.with(|state| state.values(limit))
    }
}

/// The stdin stream.
pub fn stdin() -> Stdin {
    Stdin
}

/// Read every value from stdin.
pub fn read_values() -> Result<Vec<Value>> {
    stdin().values(MAX_VALUES)
}

/// A `fmt::Write` sink that forwards to stdout.
pub struct Console;

impl Write for Console {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        write_bytes(text.as_bytes());
        Ok(())
    }
}

/// Write formatted output to stdout.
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

/// Write text to stdout.
pub fn print(text: &str) {
    write_bytes(text.as_bytes());
}

/// Print a formatted line to stdout.
#[macro_export]
macro_rules! println {
    () => { $crate::io::print_args(format_args!("\n")) };
    ($($arg:tt)*) => {
        $crate::io::print_args(format_args!("{}\n", format_args!($($arg)*)))
    };
}

/// Print a formatted line to stderr.
#[macro_export]
macro_rules! eprintln {
    () => { $crate::io::write_stderr_bytes(b"\n") };
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let mut sink = $crate::io::Stderr;
        let _ = write!(&mut sink, "{}\n", format_args!($($arg)*));
    }};
}

/// Read a whole file and return it as bytes, for utilities.
pub fn read_file(path: &str) -> crate::Result<Vec<u8>> {
    let file = crate::fs::open(path)?;
    file.read_to_end(1 << 20)
}
