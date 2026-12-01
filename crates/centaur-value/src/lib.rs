//! Typed shell and stream values.
//!
//! Pipelines move these values between builtins, utilities, and external
//! programs, so every stage has a well-defined input and output type. Sizes and
//! durations are first-class so `where size > 1kb` compares numbers, not
//! strings.
//!
//! This crate is pure `no_std` logic with no syscalls and no unsafe code.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cmp::Ordering;

/// One shell value.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// A signed integer.
    Int(i64),
    /// A floating-point number.
    Float(f64),
    /// A boolean.
    Bool(bool),
    /// A string.
    Str(String),
    /// A filesystem path (displayed like a string).
    Path(String),
    /// Raw bytes.
    Bytes(Vec<u8>),
    /// A duration in nanoseconds.
    Duration(u64),
    /// A byte size.
    Size(u64),
    /// An ordered list.
    List(Vec<Value>),
    /// A named record.
    Record(Vec<(String, Value)>),
    /// A column-oriented table.
    Table(Table),
}

/// A table with named columns.
#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    /// Column names, in display order.
    pub columns: Vec<String>,
    /// Rows, each with `columns.len()` cells.
    pub rows: Vec<Vec<Value>>,
}

impl Table {
    /// Build a table, padding or truncating rows to the column count.
    pub fn new(columns: Vec<String>, mut rows: Vec<Vec<Value>>) -> Self {
        for row in &mut rows {
            row.resize(columns.len(), Value::Str(String::new()));
        }
        Self { columns, rows }
    }

    /// Column index for `name`.
    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|column| column == name)
    }

    /// Project the table onto `columns`, preserving their requested order.
    ///
    /// A missing source cell becomes an empty string rather than a panic; the
    /// public fields mean a caller can hand us a ragged row.
    pub fn select(&self, columns: &[String]) -> Table {
        let mut rows: Vec<Vec<Value>> = Vec::new();
        for row in &self.rows {
            let mut cells: Vec<Value> = Vec::new();
            for name in columns {
                let value = match self.column(name) {
                    Some(index) => match row.get(index) {
                        Some(cell) => cell.clone(),
                        None => default_value(),
                    },
                    None => default_value(),
                };
                cells.push(value);
            }
            rows.push(cells);
        }
        Table::new(columns.to_vec(), rows)
    }

    /// Sort rows by a column, keeping the header.
    ///
    /// A ragged row sorts as if the missing cell were empty, so the public
    /// fields cannot make this panic.
    pub fn sort_by(&mut self, column: usize, descending: bool) {
        self.rows.sort_by(|left, right| {
            let ordering = match (left.get(column), right.get(column)) {
                (Some(left), Some(right)) => compare(left, right),
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Less,
                (Some(_), None) => Ordering::Greater,
            };
            if descending {
                ordering.reverse()
            } else {
                ordering
            }
        });
    }
}

/// An empty string value, used when a table row is short.
fn default_value() -> Value {
    Value::Str(String::new())
}

impl Value {
    /// A short type name.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Bool(_) => "bool",
            Value::Str(_) => "string",
            Value::Path(_) => "path",
            Value::Bytes(_) => "bytes",
            Value::Duration(_) => "duration",
            Value::Size(_) => "size",
            Value::List(_) => "list",
            Value::Record(_) => "record",
            Value::Table(_) => "table",
        }
    }

    /// Numeric view used by comparisons and sorting.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(value) => Some(*value as f64),
            Value::Float(value) => Some(*value),
            Value::Size(value) | Value::Duration(value) => Some(*value as f64),
            _ => None,
        }
    }

    /// Display form used by `echo`, `get`, and table cells.
    pub fn display(&self) -> String {
        match self {
            Value::Int(value) => format!("{value}"),
            Value::Float(value) => format!("{value}"),
            Value::Bool(value) => String::from(if *value { "true" } else { "false" }),
            Value::Str(value) | Value::Path(value) => value.clone(),
            Value::Bytes(bytes) => format!("<{} bytes>", bytes.len()),
            Value::Duration(nanos) => format_duration(*nanos),
            Value::Size(bytes) => format_size(*bytes),
            Value::List(values) => {
                let parts: Vec<String> = values.iter().map(Value::display).collect();
                format!("[{}]", parts.join(", "))
            }
            Value::Record(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|(name, value)| format!("{name}={}", value.display()))
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
            Value::Table(table) => render_table(table, false),
        }
    }

    /// The bytes written by a redirection.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Value::Bytes(bytes) => bytes.clone(),
            Value::Table(table) => render_table(table, true).into_bytes(),
            other => {
                let mut text = other.display();
                text.push('\n');
                text.into_bytes()
            }
        }
    }
}

/// Compare two values numerically when possible, lexically otherwise.
pub fn compare(left: &Value, right: &Value) -> Ordering {
    match (left.as_f64(), right.as_f64()) {
        (Some(left), Some(right)) => left.partial_cmp(&right).unwrap_or(Ordering::Equal),
        _ => left.display().cmp(&right.display()),
    }
}

/// Format a byte count with binary units.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["b", "kb", "mb", "gb", "tb"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes}b")
    } else if value >= 10.0 {
        format!("{value:.0}{}", UNITS[unit])
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

/// Format a duration.
pub fn format_duration(nanos: u64) -> String {
    if nanos < 1_000 {
        format!("{nanos}ns")
    } else if nanos < 1_000_000 {
        format!("{:.1}us", nanos as f64 / 1_000.0)
    } else if nanos < 1_000_000_000 {
        format!("{:.1}ms", nanos as f64 / 1_000_000.0)
    } else {
        format!("{:.1}s", nanos as f64 / 1_000_000_000.0)
    }
}

/// Parse a size literal such as `1kb`, `512`, or `2mb`.
pub fn parse_size(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let (number, multiplier) = if let Some(rest) = lower.strip_suffix("kb") {
        (rest, 1024u64)
    } else if let Some(rest) = lower.strip_suffix("mb") {
        (rest, 1024 * 1024)
    } else if let Some(rest) = lower.strip_suffix("gb") {
        (rest, 1024 * 1024 * 1024)
    } else if let Some(rest) = lower.strip_suffix('b') {
        (rest, 1)
    } else {
        (lower.as_str(), 1)
    };
    let number: u64 = number.trim().parse().ok()?;
    number.checked_mul(multiplier)
}

/// Parse a duration literal such as `250ms`, `2s`, or `1min`.
pub fn parse_duration(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let (number, multiplier) = if let Some(rest) = lower.strip_suffix("min") {
        (rest, 60_000_000_000u64)
    } else if let Some(rest) = lower.strip_suffix("ms") {
        (rest, 1_000_000)
    } else if let Some(rest) = lower.strip_suffix("us") {
        (rest, 1_000)
    } else if let Some(rest) = lower.strip_suffix("ns") {
        (rest, 1)
    } else if let Some(rest) = lower.strip_suffix('s') {
        (rest, 1_000_000_000)
    } else {
        (lower.as_str(), 1_000_000_000)
    };
    let number: u64 = number.trim().parse().ok()?;
    number.checked_mul(multiplier)
}

/// Render a table with aligned ASCII borders, or as tab-separated rows when
/// `plain` is set (for pipes and redirection).
///
/// Widths are measured in characters, not bytes, and a short row is padded
/// rather than indexed out of bounds.
pub fn render_table(table: &Table, plain: bool) -> String {
    if plain {
        let mut out = String::new();
        out.push_str(&table.columns.join("\t"));
        out.push('\n');
        for row in &table.rows {
            let cells: Vec<String> = (0..table.columns.len())
                .map(|index| {
                    row.get(index)
                        .cloned()
                        .unwrap_or_else(default_value)
                        .display()
                })
                .collect();
            out.push_str(&cells.join("\t"));
            out.push('\n');
        }
        return out;
    }

    let mut widths: Vec<usize> = table
        .columns
        .iter()
        .map(|column| column.chars().count())
        .collect();
    for row in &table.rows {
        for (index, width) in widths.iter_mut().enumerate() {
            let count = row
                .get(index)
                .map(|cell| cell.display().chars().count())
                .unwrap_or(0);
            *width = (*width).max(count);
        }
    }

    let border = {
        let mut line = String::from("+");
        for width in &widths {
            line.push_str(&"-".repeat(width + 2));
            line.push('+');
        }
        line.push('\n');
        line
    };

    let mut out = String::new();
    out.push_str(&border);
    out.push('|');
    for (index, column) in table.columns.iter().enumerate() {
        out.push(' ');
        out.push_str(column);
        out.push_str(&" ".repeat(widths[index].saturating_sub(column.chars().count())));
        out.push_str(" |");
    }
    out.push('\n');
    out.push_str(&border);
    for row in &table.rows {
        out.push('|');
        for (index, width) in widths.iter().enumerate() {
            let text = row
                .get(index)
                .cloned()
                .unwrap_or_else(default_value)
                .display();
            out.push(' ');
            out.push_str(&text);
            out.push_str(&" ".repeat(width.saturating_sub(text.chars().count())));
            out.push_str(" |");
        }
        out.push('\n');
    }
    out.push_str(&border);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn sizes_parse_and_format() {
        assert_eq!(parse_size("1kb"), Some(1024));
        assert_eq!(parse_size("2MB"), Some(2 * 1024 * 1024));
        assert_eq!(parse_size("17"), Some(17));
        assert_eq!(parse_size("17b"), Some(17));
        assert_eq!(format_size(2048), "2.0kb");
        assert_eq!(format_size(4096), "4.0kb");
        assert_eq!(format_size(12), "12b");
    }

    #[test]
    fn durations_parse_and_format() {
        assert_eq!(parse_duration("250ms"), Some(250_000_000));
        assert_eq!(parse_duration("2s"), Some(2_000_000_000));
        assert_eq!(format_duration(1_500_000), "1.5ms");
    }

    #[test]
    fn numeric_comparison_ignores_units() {
        assert_eq!(
            compare(&Value::Size(2048), &Value::Int(2048)),
            Ordering::Equal
        );
        assert_eq!(compare(&Value::Int(1), &Value::Size(2048)), Ordering::Less);
    }

    #[test]
    fn table_renders_ascii_borders() {
        let table = Table::new(
            vec![String::from("name"), String::from("size")],
            vec![
                vec![Value::Str(String::from("a")), Value::Size(10)],
                vec![Value::Str(String::from("big")), Value::Size(2048)],
            ],
        );
        let rendered = render_table(&table, false);
        assert!(rendered.starts_with("+------+-------+\n"));
        assert!(rendered.contains("| big  | 2.0kb |"));
        let plain = render_table(&table, true);
        assert_eq!(plain, "name\tsize\na\t10b\nbig\t2.0kb\n");
    }

    #[test]
    fn sort_by_column_orders_sizes_numerically() {
        let mut table = Table::new(
            vec![String::from("size")],
            vec![
                vec![Value::Size(2048)],
                vec![Value::Size(12)],
                vec![Value::Size(512)],
            ],
        );
        table.sort_by(0, false);
        let values: Vec<u64> = table
            .rows
            .iter()
            .map(|row| match &row[0] {
                Value::Size(size) => *size,
                _ => 0,
            })
            .collect();
        assert_eq!(values, vec![12, 512, 2048]);
    }

    #[test]
    fn ragged_and_unicode_tables_do_not_panic() {
        let table = Table {
            columns: vec![String::from("name"), String::from("v")],
            rows: vec![
                vec![Value::Str(String::from("héllo"))],
                vec![Value::Str(String::from("x")), Value::Int(1)],
                vec![
                    Value::Str(String::from("longer")),
                    Value::Int(2),
                    Value::Int(3),
                ],
            ],
        };
        let rendered = render_table(&table, false);
        assert!(rendered.contains("héllo"));
        assert!(rendered.contains("longer"));
        let plain = render_table(&table, true);
        assert!(plain.contains("héllo\t\n"));
    }

    #[test]
    fn select_tolerates_ragged_rows() {
        let table = Table {
            columns: vec![String::from("a"), String::from("b")],
            rows: vec![vec![Value::Int(1)]],
        };
        let selected = table.select(&[String::from("b"), String::from("missing")]);
        assert_eq!(selected.columns.len(), 2);
        assert_eq!(selected.rows[0].len(), 2);
        assert_eq!(selected.rows[0][0], Value::Str(String::new()));
    }

    #[test]
    fn sort_tolerates_ragged_rows() {
        let mut table = Table {
            columns: vec![String::from("a"), String::from("b")],
            rows: vec![vec![Value::Int(2)], vec![Value::Int(2), Value::Int(1)]],
        };
        table.sort_by(1, false);
        assert_eq!(table.rows.len(), 2);
    }
}
