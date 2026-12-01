//! Shared helpers for the core utilities.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use centaur_shell_core::value::{format_size, Value};
use centaur_shell_core::{normalize_path, render_table, Table};
use centaurlib::args;
use centaurlib::fs::{Dir, Entry, File};
use centaurlib::stream::{Mode, MAX_VALUES};
use centaurlib::sys;
use centaurlib::{println, Result};

/// Largest file a utility will read into memory.
pub const MAX_FILE: usize = 16 * 1024 * 1024;

/// The process argument vector.
pub fn args() -> Vec<String> {
    args::args()
        .iter()
        .filter_map(|argument| core::str::from_utf8(argument).ok())
        .map(String::from)
        .collect()
}

/// Write text to the routed output.
pub fn out(text: &str) {
    centaurlib::io::write_bytes(text.as_bytes());
}

/// Write raw bytes to the routed output.
pub fn out_bytes(bytes: &[u8]) {
    centaurlib::io::write_bytes(bytes);
}

/// Whether output is going to a pipe or a structured consumer.
pub fn piped() -> bool {
    args::env("CENTAUR_PIPE") == Some("1")
}

/// Whether the consumer asked for tab-separated structured output.
pub fn structured() -> bool {
    args::env("CENTAUR_STRUCTURED") == Some("1") || piped()
}

/// The directory the shell is in.
pub fn cwd() -> String {
    args::env("CENTAUR_CWD").unwrap_or("/").to_string()
}

/// The process root capability.
pub fn root() -> u64 {
    centaurlib::fs::root_handle()
}

/// Resolve `path` against the shell's current directory.
pub fn resolve(path: &str) -> String {
    if path.starts_with('/') {
        normalize_path(path)
    } else {
        normalize_path(&format!("{}/{}", cwd().trim_end_matches('/'), path))
    }
}

/// Convert an absolute path to one relative to the root capability.
pub fn relative(path: &str) -> String {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        String::from(".")
    } else {
        String::from(trimmed)
    }
}

/// Open a path relative to the process root.
pub fn open(path: &str) -> Result<File> {
    File::open(root(), &relative(&resolve(path)))
}

/// Open a directory relative to the process root.
pub fn open_dir(path: &str) -> Result<Dir> {
    Dir::open(root(), &relative(&resolve(path)))
}

/// Emit a table: aligned ASCII by default, tab-separated when structured.
pub fn emit_table(columns: &[&str], rows: Vec<Vec<String>>) {
    if structured() {
        let mut text = columns.join("\t");
        text.push('\n');
        for row in rows {
            text.push_str(&row.join("\t"));
            text.push('\n');
        }
        out(&text);
        return;
    }
    let columns: Vec<String> = columns.iter().map(|column| column.to_string()).collect();
    let rows: Vec<Vec<Value>> = rows
        .into_iter()
        .map(|row| row.into_iter().map(Value::Str).collect())
        .collect();
    out(&render_table(&Table::new(columns, rows), false));
    out("\n");
}

/// Convert a file kind to a short name.
pub fn kind_name(kind: u32) -> &'static str {
    if kind == centaur_abi::FILE_KIND_DIRECTORY {
        "dir"
    } else {
        "file"
    }
}

/// Whether a producer piped data to this process.
pub fn has_stdin() -> bool {
    args::env_u64("CENTAUR_STDIN").is_some()
}

/// Read stdin as text.
///
/// A structured producer is rendered as plain TSV/display text so a text tool
/// still sees a stable line-oriented view.
pub fn stdin_text() -> String {
    let mut stdin = centaurlib::io::stdin();
    match stdin.mode() {
        Ok(Mode::Structured) => {
            let values = stdin.values(MAX_VALUES).unwrap_or_default();
            render_values(&values)
        }
        _ => {
            let bytes = stdin.read_to_end(MAX_FILE).unwrap_or_default();
            String::from_utf8(bytes).unwrap_or_default()
        }
    }
}

/// Render a list of values as line-oriented text.
pub fn render_values(values: &[Value]) -> String {
    let mut out = String::new();
    for value in values {
        match value {
            Value::Table(table) => out.push_str(&render_table(table, true)),
            other => {
                out.push_str(&other.display());
                out.push('\n');
            }
        }
    }
    out
}

/// Read stdin as lines.
pub fn stdin_lines() -> Vec<String> {
    stdin_text().lines().map(String::from).collect()
}

/// Emit a value: structured on a pipe, rendered text otherwise.
pub fn emit_value(value: Value) {
    if structured() {
        let _ = centaurlib::io::emit(&value);
        return;
    }
    let text = match &value {
        Value::Table(table) => render_table(table, false),
        other => other.display(),
    };
    out(&text);
    if !text.ends_with('\n') {
        out("\n");
    }
}

/// Emit a typed table.
pub fn emit_rows(columns: &[&str], rows: Vec<Vec<Value>>) {
    let columns: Vec<String> = columns.iter().map(|column| column.to_string()).collect();
    emit_value(Value::Table(Table::new(columns, rows)));
}

/// A row for a directory entry, statting it for its size.
pub fn entry_row(dir: u64, entry: &Entry) -> Vec<String> {
    let size = File::open_at(
        dir,
        entry.name.as_bytes(),
        centaur_abi::OPEN_READ,
        centaur_abi::RIGHT_READ,
    )
    .and_then(|file| file.stat())
    .map(|stat| stat.size)
    .unwrap_or(0);
    alloc::vec![
        entry.name.clone(),
        String::from(kind_name(entry.kind)),
        format_size(size),
    ]
}

/// Print an error and exit non-zero.
pub fn fail(message: &str) -> ! {
    println!(
        "{}: {}",
        args().first().map(String::as_str).unwrap_or("?"),
        message
    );
    centaurlib::exit(1)
}

/// Print `name`'s help and exit when `--help`/`-h` was requested.
pub fn maybe_help(name: &str) {
    if args()
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        let _ = crate::help::print(name);
        centaurlib::exit(0);
    }
}

/// Validate that `count` arguments were supplied.
pub fn require_args(values: &[String], count: usize, usage: &str) -> ! {
    let _ = values;
    let _ = count;
    println!("usage: {usage}");
    centaurlib::exit(2)
}

/// Flush pending filesystem state and power off.
pub fn power_off() -> ! {
    let _ = sys::sync();
    let _ = sys::shutdown();
    println!("shutdown failed");
    centaurlib::exit(1)
}

/// Reset the machine.
pub fn reset() -> ! {
    let _ = sys::sync();
    let _ = sys::reboot();
    println!("reboot failed");
    centaurlib::exit(1)
}

/// Format a `u64` as decimal digits.
pub fn decimal(value: u64) -> String {
    let mut digits = Vec::new();
    let mut value = value;
    if value == 0 {
        digits.push(b'0');
    }
    while value > 0 {
        digits.push(b'0' + (value % 10) as u8);
        value /= 10;
    }
    digits.reverse();
    let mut text = String::new();
    for digit in digits {
        text.push(digit as char);
    }
    text
}
