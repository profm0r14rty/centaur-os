//! Stream negotiation and the typed value wire format.
//!
//! A pipe carries bytes. The first byte says how to read the rest:
//!
//! - [`MODE_RAW`]: arbitrary bytes, so a text-only tool keeps working;
//! - [`MODE_STRUCTURED`]: a sequence of length-prefixed value frames.
//!
//! Frames are little-endian and self-delimiting. This crate is pure
//! `no_std` logic: it never touches a syscall, never panics on untrusted input,
//! and every length and count is checked against a fixed budget before it is
//! used to allocate.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

use centaur_value::{Table, Value};

/// First stream byte: the rest is uninterpreted bytes.
pub const MODE_RAW: u8 = 0;
/// First stream byte: the rest is a sequence of value frames.
pub const MODE_STRUCTURED: u8 = 1;

/// Bytes in a frame's length prefix.
pub const FRAME_HEADER: usize = 4;
/// Largest payload accepted in one frame.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Largest nesting depth of lists, records, and table cells.
pub const MAX_DEPTH: usize = 32;
/// Largest element count in a list, record, or table.
pub const MAX_ITEMS: usize = 65_536;
/// Largest column count in a table.
pub const MAX_COLUMNS: usize = 1_024;
/// Largest single string, path, or field name.
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
/// Largest number of values constructed while decoding one frame.
pub const MAX_DECODED_NODES: usize = 65_536;

/// How to interpret a stream after its first byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Arbitrary bytes.
    Raw,
    /// Typed value frames.
    Structured,
}

impl Mode {
    /// Decode the negotiation byte, or [`WireError::InvalidMode`].
    pub const fn from_byte(byte: u8) -> Result<Self, WireError> {
        match byte {
            MODE_RAW => Ok(Self::Raw),
            MODE_STRUCTURED => Ok(Self::Structured),
            other => Err(WireError::InvalidMode(other)),
        }
    }

    /// The negotiation byte for this mode.
    pub const fn byte(self) -> u8 {
        match self {
            Self::Raw => MODE_RAW,
            Self::Structured => MODE_STRUCTURED,
        }
    }
}

/// Why a stream or frame could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    /// The input ended before the frame or value was complete.
    Short,
    /// The first byte is not a stream mode.
    InvalidMode(u8),
    /// Unknown value tag.
    InvalidTag(u8),
    /// A boolean byte other than zero or one.
    InvalidBool(u8),
    /// A string or path was not valid UTF-8.
    InvalidUtf8,
    /// A length, count, or allocation exceeds the budget.
    TooLarge,
    /// Nesting is deeper than [`MAX_DEPTH`].
    TooDeep,
    /// The payload is internally inconsistent (ragged table, zero length,
    /// trailing bytes).
    Malformed,
}

/// Encode one value as a complete frame (length prefix included).
pub fn encode_frame(value: &Value) -> Result<Vec<u8>, WireError> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0u8; FRAME_HEADER]);
    let mut budget = MAX_DECODED_NODES;
    encode_value(value, &mut out, 0, &mut budget)?;
    let len = out.len() - FRAME_HEADER;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(WireError::TooLarge);
    }
    let len = u32::try_from(len).map_err(|_| WireError::TooLarge)?;
    out[0..FRAME_HEADER].copy_from_slice(&len.to_le_bytes());
    Ok(out)
}

/// Decode exactly one frame from the front of `bytes`.
///
/// Returns the value and the number of bytes consumed. Bytes after the frame
/// are left alone; use [`take_frame`] for a stream.
pub fn decode_frame(bytes: &[u8]) -> Result<(Value, usize), WireError> {
    if bytes.len() < FRAME_HEADER {
        return Err(WireError::Short);
    }
    let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if len == 0 {
        return Err(WireError::Malformed);
    }
    let len = usize::try_from(len).map_err(|_| WireError::TooLarge)?;
    if len > MAX_FRAME_BYTES {
        return Err(WireError::TooLarge);
    }
    let total = FRAME_HEADER.checked_add(len).ok_or(WireError::TooLarge)?;
    let payload = bytes.get(FRAME_HEADER..total).ok_or(WireError::Short)?;
    let mut reader = Reader {
        bytes: payload,
        position: 0,
        budget: MAX_DECODED_NODES,
    };
    let value = reader.decode_value(0)?;
    if reader.position != payload.len() {
        return Err(WireError::Malformed);
    }
    Ok((value, total))
}

/// Remove and decode one complete frame from `buffer`.
///
/// `Ok(None)` means more bytes are needed; the buffer keeps the partial frame.
/// An oversized declared length fails immediately instead of waiting for bytes
/// that can never be accepted.
pub fn take_frame(buffer: &mut Vec<u8>) -> Result<Option<Value>, WireError> {
    if buffer.len() < FRAME_HEADER {
        return Ok(None);
    }
    let len = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
    if len == 0 {
        return Err(WireError::Malformed);
    }
    let len = usize::try_from(len).map_err(|_| WireError::TooLarge)?;
    if len > MAX_FRAME_BYTES {
        return Err(WireError::TooLarge);
    }
    let total = FRAME_HEADER.checked_add(len).ok_or(WireError::TooLarge)?;
    if buffer.len() < total {
        return Ok(None);
    }
    let (value, used) = decode_frame(&buffer[..total])?;
    buffer.drain(..used);
    Ok(Some(value))
}

/// Spend one node from the decode/encode budget.
fn spend(budget: &mut usize) -> Result<(), WireError> {
    if *budget == 0 {
        return Err(WireError::TooLarge);
    }
    *budget -= 1;
    Ok(())
}

/// Write a `u32` length after checking the text limit.
fn write_text(text: &str, out: &mut Vec<u8>) -> Result<(), WireError> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(WireError::TooLarge);
    }
    let len = u32::try_from(text.len()).map_err(|_| WireError::TooLarge)?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

/// Write a `u32` item count.
fn write_count(count: usize, limit: usize, out: &mut Vec<u8>) -> Result<(), WireError> {
    if count > limit {
        return Err(WireError::TooLarge);
    }
    let count = u32::try_from(count).map_err(|_| WireError::TooLarge)?;
    out.extend_from_slice(&count.to_le_bytes());
    Ok(())
}

fn encode_value(
    value: &Value,
    out: &mut Vec<u8>,
    depth: usize,
    budget: &mut usize,
) -> Result<(), WireError> {
    if depth > MAX_DEPTH {
        return Err(WireError::TooDeep);
    }
    spend(budget)?;
    match value {
        Value::Int(value) => {
            out.push(0x01);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Value::Float(value) => {
            out.push(0x02);
            out.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        Value::Bool(value) => {
            out.push(0x03);
            out.push(u8::from(*value));
        }
        Value::Str(value) => {
            out.push(0x04);
            write_text(value, out)?;
        }
        Value::Path(value) => {
            out.push(0x05);
            write_text(value, out)?;
        }
        Value::Bytes(bytes) => {
            out.push(0x06);
            if bytes.len() > MAX_FRAME_BYTES {
                return Err(WireError::TooLarge);
            }
            let len = u32::try_from(bytes.len()).map_err(|_| WireError::TooLarge)?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Value::Duration(nanos) => {
            out.push(0x07);
            out.extend_from_slice(&nanos.to_le_bytes());
        }
        Value::Size(bytes) => {
            out.push(0x08);
            out.extend_from_slice(&bytes.to_le_bytes());
        }
        Value::List(values) => {
            out.push(0x09);
            write_count(values.len(), MAX_ITEMS, out)?;
            for value in values {
                encode_value(value, out, depth + 1, budget)?;
            }
        }
        Value::Record(fields) => {
            out.push(0x0A);
            write_count(fields.len(), MAX_ITEMS, out)?;
            for (name, value) in fields {
                write_text(name, out)?;
                encode_value(value, out, depth + 1, budget)?;
            }
        }
        Value::Table(table) => {
            out.push(0x0B);
            write_count(table.columns.len(), MAX_COLUMNS, out)?;
            for column in &table.columns {
                write_text(column, out)?;
            }
            write_count(table.rows.len(), MAX_ITEMS, out)?;
            for row in &table.rows {
                if row.len() != table.columns.len() {
                    return Err(WireError::Malformed);
                }
                for cell in row {
                    encode_value(cell, out, depth + 1, budget)?;
                }
            }
        }
    }
    Ok(())
}

/// A bounds-checked cursor over one frame payload.
struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
    budget: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.bytes.len() - self.position
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], WireError> {
        let end = self
            .position
            .checked_add(count)
            .ok_or(WireError::TooLarge)?;
        let slice = self.bytes.get(self.position..end).ok_or(WireError::Short)?;
        self.position = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32, WireError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, WireError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn read_count(&mut self, limit: usize) -> Result<usize, WireError> {
        let count = usize::try_from(self.read_u32()?).map_err(|_| WireError::TooLarge)?;
        if count > limit {
            return Err(WireError::TooLarge);
        }
        Ok(count)
    }

    fn read_text(&mut self) -> Result<String, WireError> {
        let len = usize::try_from(self.read_u32()?).map_err(|_| WireError::TooLarge)?;
        if len > MAX_TEXT_BYTES {
            return Err(WireError::TooLarge);
        }
        let bytes = self.take(len)?;
        let text = core::str::from_utf8(bytes).map_err(|_| WireError::InvalidUtf8)?;
        Ok(String::from(text))
    }

    /// Reserve room for one more element without aborting on allocation
    /// failure. `push` after a successful reserve cannot reallocate.
    fn reserve_one<T>(values: &mut Vec<T>) -> Result<(), WireError> {
        values.try_reserve(1).map_err(|_| WireError::TooLarge)
    }

    fn decode_value(&mut self, depth: usize) -> Result<Value, WireError> {
        if depth > MAX_DEPTH {
            return Err(WireError::TooDeep);
        }
        if self.budget == 0 {
            return Err(WireError::TooLarge);
        }
        self.budget -= 1;
        let tag = self.read_u8()?;
        let value = match tag {
            0x01 => Value::Int(self.read_u64()? as i64),
            0x02 => Value::Float(f64::from_bits(self.read_u64()?)),
            0x03 => match self.read_u8()? {
                0 => Value::Bool(false),
                1 => Value::Bool(true),
                other => return Err(WireError::InvalidBool(other)),
            },
            0x04 => Value::Str(self.read_text()?),
            0x05 => Value::Path(self.read_text()?),
            0x06 => {
                let len = usize::try_from(self.read_u32()?).map_err(|_| WireError::TooLarge)?;
                if len > MAX_FRAME_BYTES {
                    return Err(WireError::TooLarge);
                }
                Value::Bytes(self.take(len)?.to_vec())
            }
            0x07 => Value::Duration(self.read_u64()?),
            0x08 => Value::Size(self.read_u64()?),
            0x09 => {
                let count = self.read_count(MAX_ITEMS)?;
                if count > self.remaining() {
                    // Every value needs at least a tag byte.
                    return Err(WireError::TooLarge);
                }
                let mut values = Vec::new();
                for _ in 0..count {
                    Self::reserve_one(&mut values)?;
                    values.push(self.decode_value(depth + 1)?);
                }
                Value::List(values)
            }
            0x0A => {
                let count = self.read_count(MAX_ITEMS)?;
                let mut fields = Vec::new();
                for _ in 0..count {
                    let name = self.read_text()?;
                    let value = self.decode_value(depth + 1)?;
                    Self::reserve_one(&mut fields)?;
                    fields.push((name, value));
                }
                Value::Record(fields)
            }
            0x0B => {
                let columns = self.read_count(MAX_COLUMNS)?;
                let mut names = Vec::new();
                for _ in 0..columns {
                    Self::reserve_one(&mut names)?;
                    names.push(self.read_text()?);
                }
                let rows = self.read_count(MAX_ITEMS)?;
                let mut decoded_rows = Vec::new();
                for _ in 0..rows {
                    let mut row = Vec::new();
                    for _ in 0..columns {
                        Self::reserve_one(&mut row)?;
                        row.push(self.decode_value(depth + 1)?);
                    }
                    Self::reserve_one(&mut decoded_rows)?;
                    decoded_rows.push(row);
                }
                Value::Table(Table {
                    columns: names,
                    rows: decoded_rows,
                })
            }
            other => return Err(WireError::InvalidTag(other)),
        };
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use proptest::prelude::*;

    fn round_trip(value: &Value) {
        let encoded = encode_frame(value).expect("encode");
        let (decoded, used) = decode_frame(&encoded).expect("decode");
        assert_eq!(used, encoded.len());
        let reencoded = encode_frame(&decoded).expect("re-encode");
        assert_eq!(encoded, reencoded, "value did not survive a round trip");
    }

    #[test]
    fn every_variant_round_trips() {
        let table = Table::new(
            vec![String::from("name"), String::from("size")],
            vec![vec![Value::Str(String::from("a")), Value::Size(1024)]],
        );
        let values = vec![
            Value::Int(-42),
            Value::Float(1.5),
            Value::Bool(true),
            Value::Str(String::from("hello")),
            Value::Path(String::from("/etc/passwd")),
            Value::Bytes(vec![0, 1, 2, 255]),
            Value::Duration(1_500_000),
            Value::Size(2048),
            Value::List(vec![Value::Int(1), Value::Str(String::from("two"))]),
            Value::Record(vec![
                (String::from("a"), Value::Int(1)),
                (String::from("b"), Value::Bool(false)),
            ]),
            Value::Table(table),
            Value::List(Vec::new()),
            Value::Record(Vec::new()),
        ];
        for value in &values {
            round_trip(value);
        }
    }

    #[test]
    fn nested_values_and_empty_tables_round_trip() {
        let empty = Value::Table(Table {
            columns: Vec::new(),
            rows: Vec::new(),
        });
        round_trip(&empty);
        let nested = Value::List(vec![Value::Record(vec![
            (String::from("list"), Value::List(vec![Value::Size(3)])),
            (String::from("table"), empty),
        ])]);
        round_trip(&nested);
    }

    #[test]
    fn nan_round_trips_by_bits() {
        let value = Value::Float(f64::NAN);
        let encoded = encode_frame(&value).expect("encode");
        let (decoded, _) = decode_frame(&encoded).expect("decode");
        match decoded {
            Value::Float(bits) => assert_eq!(bits.to_bits(), f64::NAN.to_bits()),
            other => panic!("expected a float, got {}", other.type_name()),
        }
    }

    #[test]
    fn two_frames_in_one_buffer() {
        let first = encode_frame(&Value::Int(1)).expect("encode");
        let second = encode_frame(&Value::Str(String::from("x"))).expect("encode");
        let mut buffer = first;
        buffer.extend_from_slice(&second);
        assert_eq!(take_frame(&mut buffer).expect("first"), Some(Value::Int(1)));
        assert_eq!(
            take_frame(&mut buffer).expect("second"),
            Some(Value::Str(String::from("x")))
        );
        assert_eq!(take_frame(&mut buffer).expect("empty"), None);
        assert!(buffer.is_empty());
    }

    #[test]
    fn frame_split_across_reads() {
        let frame = encode_frame(&Value::Str(String::from("split"))).expect("encode");
        let mut buffer = Vec::new();
        buffer.extend_from_slice(&frame[..2]);
        assert_eq!(take_frame(&mut buffer).expect("partial"), None);
        buffer.extend_from_slice(&frame[2..]);
        assert_eq!(
            take_frame(&mut buffer).expect("complete"),
            Some(Value::Str(String::from("split")))
        );
    }

    #[test]
    fn malformed_frames_are_rejected() {
        assert_eq!(decode_frame(&[]), Err(WireError::Short));
        assert_eq!(decode_frame(&[0, 0, 0, 0]), Err(WireError::Malformed));
        assert_eq!(
            decode_frame(&[0xff, 0xff, 0xff, 0xff]),
            Err(WireError::TooLarge)
        );
        assert_eq!(
            decode_frame(&[2, 0, 0, 0, 0x99, 0]),
            Err(WireError::InvalidTag(0x99))
        );
        assert_eq!(
            decode_frame(&[2, 0, 0, 0, 0x03, 2]),
            Err(WireError::InvalidBool(2))
        );
        // Int tag with a short body.
        assert_eq!(decode_frame(&[2, 0, 0, 0, 0x01, 0]), Err(WireError::Short));
        // Trailing byte after a complete value: keep the frame length
        // consistent and add one byte of payload.
        let mut frame = encode_frame(&Value::Int(1)).expect("encode");
        let len = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
        frame[0..4].copy_from_slice(&(len + 1).to_le_bytes());
        frame.push(0);
        assert_eq!(decode_frame(&frame), Err(WireError::Malformed));
    }

    #[test]
    fn invalid_utf8_is_rejected() {
        let frame = [
            6u8, 0, 0, 0, // payload length
            0x04, 1, 0, 0, 0, 0xff,
        ];
        assert_eq!(decode_frame(&frame), Err(WireError::InvalidUtf8));
    }

    #[test]
    fn ragged_table_is_rejected_by_the_encoder() {
        let table = Table {
            columns: vec![String::from("a"), String::from("b")],
            rows: vec![vec![Value::Int(1)]],
        };
        assert_eq!(
            encode_frame(&Value::Table(table)),
            Err(WireError::Malformed)
        );
    }

    #[test]
    fn depth_bomb_is_rejected() {
        let mut value = Value::Int(0);
        for _ in 0..(MAX_DEPTH + 2) {
            value = Value::List(vec![value]);
        }
        assert_eq!(encode_frame(&value), Err(WireError::TooDeep));
    }

    #[test]
    fn node_bomb_is_rejected() {
        let values = vec![Value::Int(0); MAX_DECODED_NODES + 1];
        assert_eq!(encode_frame(&Value::List(values)), Err(WireError::TooLarge));
    }

    #[test]
    fn modes_decode_strictly() {
        assert_eq!(Mode::from_byte(0), Ok(Mode::Raw));
        assert_eq!(Mode::from_byte(1), Ok(Mode::Structured));
        assert_eq!(Mode::from_byte(2), Err(WireError::InvalidMode(2)));
        assert_eq!(Mode::Structured.byte(), 1);
    }

    fn text_strategy() -> impl Strategy<Value = String> {
        "[a-z]{0,6}".prop_map(String::from)
    }

    fn value_strategy() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            any::<i64>().prop_map(Value::Int),
            any::<f64>().prop_map(Value::Float),
            any::<bool>().prop_map(Value::Bool),
            text_strategy().prop_map(Value::Str),
            text_strategy().prop_map(Value::Path),
            proptest::collection::vec(any::<u8>(), 0..32).prop_map(Value::Bytes),
            any::<u64>().prop_map(Value::Duration),
            any::<u64>().prop_map(Value::Size),
        ];
        leaf.prop_recursive(4, 64, 8, |inner| {
            prop_oneof![
                proptest::collection::vec(inner.clone(), 0..8).prop_map(Value::List),
                proptest::collection::vec((text_strategy(), inner.clone()), 0..8)
                    .prop_map(Value::Record),
                (
                    proptest::collection::vec(text_strategy(), 0..4),
                    proptest::collection::vec(proptest::collection::vec(inner, 0..4), 0..4)
                )
                    .prop_map(|(columns, rows)| Value::Table(Table::new(columns, rows))),
            ]
        })
    }

    proptest! {
        #[test]
        fn arbitrary_values_round_trip(value in value_strategy()) {
            round_trip(&value);
        }

        #[test]
        fn arbitrary_bytes_never_panic(data in proptest::collection::vec(any::<u8>(), 0..4096)) {
            let _ = decode_frame(&data);
            let mut buffer = data;
            let _ = take_frame(&mut buffer);
        }
    }
}
