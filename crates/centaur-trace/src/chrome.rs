//! Chrome trace-event JSON output.
//!
//! Perfetto (and the Chrome `chrome://tracing` viewer) consume a JSON object
//! with a `traceEvents` array. Hoofprint emits one instant event per record:
//! `ph` is `"i"`, `s` is `"t"` (thread scope), `ts` is microseconds derived
//! from the TSC frequency, `pid` is zero, and `tid` is the CPU index. The three
//! raw arguments live in `args` and are also summarised in the event tooltip
//! by the viewer.
//!
//! The encoder writes directly into a `fmt::Write`; no allocation or temporary
//! buffer is required, so it can run in userland with the standard library or
//! in a `no_std` tool.

use core::fmt::{self};

use crate::{events, Event};

/// Convert a raw TSC value to integer microseconds without overflowing.
pub fn tsc_to_micros(tsc: u64, tsc_hz: u64) -> u64 {
    if tsc_hz == 0 {
        return 0;
    }
    let micros = u128::from(tsc) * 1_000_000u128 / u128::from(tsc_hz);
    u64::try_from(micros).unwrap_or(u64::MAX)
}

/// Write a complete Chrome trace JSON document for `events`.
///
/// `events` must be in ascending timestamp order for the viewer's timeline to
/// make sense; the trace tool sorts before calling. Unknown ids are emitted
/// with the name `event_<id>` rather than dropped, so a newer kernel cannot
/// produce an unreadable trace for an older tool.
pub fn write_chrome_json<W: fmt::Write>(out: &mut W, events: &[Event], tsc_hz: u64) -> fmt::Result {
    out.write_str("{\"traceEvents\":[")?;
    let mut first = true;
    for event in events {
        if !first {
            out.write_char(',')?;
        }
        first = false;
        out.write_str("{\"name\":\"")?;
        match events::name_of(event.id) {
            Some(name) => write_escaped(out, name)?,
            None => {
                out.write_str("event_")?;
                write_u64(out, u64::from(event.id))?;
            }
        }
        out.write_str("\",\"cat\":\"hoofprint\",\"ph\":\"i\",\"s\":\"t\",\"ts\":")?;
        write_u64(out, tsc_to_micros(event.tsc, tsc_hz))?;
        out.write_str(",\"pid\":0,\"tid\":")?;
        write_u64(out, u64::from(event.cpu))?;
        out.write_str(",\"args\":{\"a\":")?;
        write_u64(out, u64::from(event.a))?;
        out.write_str(",\"b\":")?;
        write_u64(out, u64::from(event.b))?;
        out.write_str(",\"c\":")?;
        write_u64(out, u64::from(event.c))?;
        out.write_str(",\"seq\":")?;
        write_u64(out, u64::from(event.seq))?;
        out.write_str("}}")?;
    }
    out.write_str(
        "],\"displayTimeUnit\":\"ns\",\"metadata\":{\"hoofprint\":{\"version\":1,\"tsc_hz\":",
    )?;
    write_u64(out, tsc_hz)?;
    out.write_str(",\"capacity\":")?;
    write_u64(out, crate::RING_CAPACITY as u64)?;
    out.write_str("}}}")?;
    Ok(())
}

/// Write a JSON string body with the mandatory escapes.
fn write_escaped<W: fmt::Write>(out: &mut W, text: &str) -> fmt::Result {
    for byte in text.bytes() {
        match byte {
            b'"' => out.write_str("\\\"")?,
            b'\\' => out.write_str("\\\\")?,
            b'\n' => out.write_str("\\n")?,
            b'\r' => out.write_str("\\r")?,
            b'\t' => out.write_str("\\t")?,
            0x00..=0x1F => {
                out.write_str("\\u00")?;
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.write_char(char::from(HEX[(byte >> 4) as usize]))?;
                out.write_char(char::from(HEX[(byte & 0xF) as usize]))?;
            }
            _ => out.write_char(char::from(byte))?,
        }
    }
    Ok(())
}

/// Write an unsigned integer without `format!`.
fn write_u64<W: fmt::Write>(out: &mut W, value: u64) -> fmt::Result {
    let mut digits = [0u8; 20];
    let mut cursor = digits.len();
    let mut remaining = value;
    loop {
        cursor -= 1;
        digits[cursor] = b'0' + (remaining % 10) as u8;
        remaining /= 10;
        if remaining == 0 {
            break;
        }
    }
    // The slice is ASCII by construction.
    out.write_str(core::str::from_utf8(&digits[cursor..]).map_err(|_| fmt::Error)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::{String, ToString};
    use alloc::{format, vec::Vec};

    fn sample_events() -> [Event; 3] {
        [
            Event {
                tsc: 0,
                seq: 1,
                cpu: 0,
                id: events::SYSCALL_ENTER.raw(),
                a: 40,
                b: 0,
                c: 7,
                reserved: 0,
            },
            Event {
                tsc: 1_500_000,
                seq: 2,
                cpu: 1,
                id: events::PAGE_FAULT.raw(),
                a: 0xDEAD_BEEF,
                b: 3,
                c: 0x1234,
                reserved: 0,
            },
            Event {
                tsc: 3_000_000,
                seq: 3,
                cpu: 0,
                id: 0xFFFF,
                a: 1,
                b: 2,
                c: 3,
                reserved: 0,
            },
        ]
    }

    #[test]
    fn micros_conversion_is_exact_and_saturating() {
        assert_eq!(tsc_to_micros(0, 3_000_000_000), 0);
        assert_eq!(tsc_to_micros(3_000, 3_000_000_000), 1);
        assert_eq!(tsc_to_micros(3_000_000_000, 3_000_000_000), 1_000_000);
        assert_eq!(tsc_to_micros(u64::MAX, 1), u64::MAX);
        assert_eq!(tsc_to_micros(123, 0), 0);
    }

    #[test]
    fn encoder_emits_a_valid_trace_document() {
        let mut out = String::new();
        write_chrome_json(&mut out, &sample_events(), 3_000_000_000).expect("encode");
        let value = Json::parse(&out).expect("valid JSON");
        let root = value.object().expect("object");
        let trace = root
            .iter()
            .find(|(key, _)| key == "traceEvents")
            .map(|(_, value)| value)
            .expect("traceEvents");
        let trace = trace.array().expect("array");
        assert_eq!(trace.len(), 3);
        for (index, entry) in trace.iter().enumerate() {
            let object = entry.object().expect("event object");
            assert!(object
                .iter()
                .any(|(key, value)| key == "name"
                    && value.string().is_some_and(|name| !name.is_empty())));
            assert!(object
                .iter()
                .any(|(key, value)| key == "cat" && value.string() == Some("hoofprint")));
            assert!(object
                .iter()
                .any(|(key, value)| key == "ph" && value.string() == Some("i")));
            assert!(object
                .iter()
                .any(|(key, value)| key == "s" && value.string() == Some("t")));
            assert!(object
                .iter()
                .any(|(key, value)| key == "ts" && value.number().is_some()));
            assert!(object
                .iter()
                .any(|(key, value)| key == "pid" && value.number() == Some(0)));
            assert!(object.iter().any(|(key, value)| key == "tid"
                && value.number() == Some(u64::from(sample_events()[index].cpu))));
            let args = object
                .iter()
                .find(|(key, _)| key == "args")
                .map(|(_, value)| value.object().expect("args object"))
                .expect("args");
            for field in ["a", "b", "c", "seq"] {
                assert!(
                    args.iter()
                        .any(|(key, value)| key == field && value.number().is_some()),
                    "missing numeric arg {field}"
                );
            }
        }
        // The unknown id must still be renderable.
        assert_eq!(
            trace[2]
                .object()
                .expect("object")
                .iter()
                .find(|(key, _)| key == "name")
                .and_then(|(_, value)| value.string()),
            Some("event_65535")
        );
    }

    #[test]
    fn metadata_records_the_clock_and_capacity() {
        let mut out = String::new();
        write_chrome_json(&mut out, &[], 2_500_000_000).expect("encode");
        let value = Json::parse(&out).expect("valid JSON");
        let root = value.object().expect("object");
        let metadata = root
            .iter()
            .find(|(key, _)| key == "metadata")
            .map(|(_, value)| value.object().expect("metadata object"))
            .expect("metadata");
        let hoofprint = metadata
            .iter()
            .find(|(key, _)| key == "hoofprint")
            .map(|(_, value)| value.object().expect("hoofprint object"))
            .expect("hoofprint");
        assert!(hoofprint
            .iter()
            .any(|(key, value)| key == "tsc_hz" && value.number() == Some(2_500_000_000)));
    }

    /// A deliberately small JSON parser. The crate has no dependencies, and the
    /// schema test only needs objects, arrays, strings, and unsigned numbers.
    #[derive(Debug)]
    enum Json {
        Null,
        Bool,
        Number(u64),
        String(String),
        Array(Vec<Json>),
        Object(Vec<(String, Json)>),
    }

    impl Json {
        fn object(&self) -> Option<&[(String, Json)]> {
            match self {
                Json::Object(fields) => Some(fields),
                _ => None,
            }
        }

        fn array(&self) -> Option<&[Json]> {
            match self {
                Json::Array(values) => Some(values),
                _ => None,
            }
        }

        fn string(&self) -> Option<&str> {
            match self {
                Json::String(value) => Some(value),
                _ => None,
            }
        }

        fn number(&self) -> Option<u64> {
            match self {
                Json::Number(value) => Some(*value),
                _ => None,
            }
        }

        fn parse(text: &str) -> Result<Json, String> {
            let mut parser = Parser {
                bytes: text.as_bytes(),
                cursor: 0,
            };
            let value = parser.value()?;
            parser.skip_ws();
            if parser.cursor != parser.bytes.len() {
                return Err(format!("trailing bytes at {}", parser.cursor));
            }
            Ok(value)
        }
    }

    struct Parser<'a> {
        bytes: &'a [u8],
        cursor: usize,
    }

    impl Parser<'_> {
        fn skip_ws(&mut self) {
            while self
                .bytes
                .get(self.cursor)
                .is_some_and(|byte| byte.is_ascii_whitespace())
            {
                self.cursor += 1;
            }
        }

        fn byte(&mut self) -> Result<u8, String> {
            let byte = *self
                .bytes
                .get(self.cursor)
                .ok_or_else(|| "unexpected end".to_string())?;
            self.cursor += 1;
            Ok(byte)
        }

        fn expect(&mut self, expected: u8) -> Result<(), String> {
            let actual = self.byte()?;
            if actual != expected {
                return Err(format!(
                    "expected '{}' at {}, got '{}'",
                    expected as char,
                    self.cursor - 1,
                    actual as char
                ));
            }
            Ok(())
        }

        fn value(&mut self) -> Result<Json, String> {
            self.skip_ws();
            match self.bytes.get(self.cursor).copied() {
                Some(b'{') => self.object(),
                Some(b'[') => self.array(),
                Some(b'"') => self.string(),
                Some(b't') => self.literal("true", Json::Bool),
                Some(b'f') => self.literal("false", Json::Bool),
                Some(b'n') => self.literal("null", Json::Null),
                Some(byte) if byte.is_ascii_digit() => self.number(),
                other => Err(format!("unexpected {:?} at {}", other, self.cursor)),
            }
        }

        fn literal(&mut self, text: &str, value: Json) -> Result<Json, String> {
            if self.bytes[self.cursor..].starts_with(text.as_bytes()) {
                self.cursor += text.len();
                Ok(value)
            } else {
                Err(format!("bad literal at {}", self.cursor))
            }
        }

        fn object(&mut self) -> Result<Json, String> {
            self.expect(b'{')?;
            let mut fields = Vec::new();
            self.skip_ws();
            if self.bytes.get(self.cursor) == Some(&b'}') {
                self.cursor += 1;
                return Ok(Json::Object(fields));
            }
            loop {
                self.skip_ws();
                let key = self.string()?;
                let key = match key {
                    Json::String(key) => key,
                    _ => return Err("object key must be a string".to_string()),
                };
                self.skip_ws();
                self.expect(b':')?;
                let value = self.value()?;
                fields.push((key, value));
                self.skip_ws();
                match self.byte()? {
                    b',' => continue,
                    b'}' => return Ok(Json::Object(fields)),
                    other => return Err(format!("bad object separator '{}'", other as char)),
                }
            }
        }

        fn array(&mut self) -> Result<Json, String> {
            self.expect(b'[')?;
            let mut values = Vec::new();
            self.skip_ws();
            if self.bytes.get(self.cursor) == Some(&b']') {
                self.cursor += 1;
                return Ok(Json::Array(values));
            }
            loop {
                values.push(self.value()?);
                self.skip_ws();
                match self.byte()? {
                    b',' => continue,
                    b']' => return Ok(Json::Array(values)),
                    other => return Err(format!("bad array separator '{}'", other as char)),
                }
            }
        }

        fn string(&mut self) -> Result<Json, String> {
            self.expect(b'"')?;
            let mut text = String::new();
            loop {
                match self.byte()? {
                    b'"' => return Ok(Json::String(text)),
                    b'\\' => match self.byte()? {
                        b'"' => text.push('"'),
                        b'\\' => text.push('\\'),
                        b'n' => text.push('\n'),
                        b'r' => text.push('\r'),
                        b't' => text.push('\t'),
                        b'u' => {
                            let mut code = 0u32;
                            for _ in 0..4 {
                                let byte = self.byte()?;
                                let digit = (byte as char)
                                    .to_digit(16)
                                    .ok_or_else(|| "bad \\u escape".to_string())?;
                                code = code * 16 + digit;
                            }
                            text.push(char::from_u32(code).ok_or("bad code point")?);
                        }
                        other => return Err(format!("bad escape '{}'", other as char)),
                    },
                    byte => text.push(char::from(byte)),
                }
            }
        }

        fn number(&mut self) -> Result<Json, String> {
            let mut value = 0u64;
            let mut digits = 0;
            while let Some(byte) = self.bytes.get(self.cursor).copied() {
                if !byte.is_ascii_digit() {
                    break;
                }
                value = value
                    .checked_mul(10)
                    .and_then(|value| value.checked_add(u64::from(byte - b'0')))
                    .ok_or_else(|| "number overflow".to_string())?;
                digits += 1;
                self.cursor += 1;
            }
            if digits == 0 {
                return Err("empty number".to_string());
            }
            if self
                .bytes
                .get(self.cursor)
                .is_some_and(|byte| *byte == b'.')
            {
                return Err("fractional numbers are not used by Hoofprint".to_string());
            }
            Ok(Json::Number(value))
        }
    }
}
