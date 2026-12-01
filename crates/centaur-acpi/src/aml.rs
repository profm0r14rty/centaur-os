//! Minimal scanner for the ACPI `_S5` sleep-type package.
//!
//! This is **not** an AML interpreter. It does not build a namespace, evaluate
//! control methods, resolve references, or execute anything. It looks for one
//! very specific shape that firmware uses to define the soft-off state:
//!
//! ```text
//! Name (_S5, Package (0x02) { <SLP_TYP_a>, <SLP_TYP_b> })
//! ```
//!
//! The scanner searches for `NameOp` followed by the `_S5` name segment (with
//! optional `\` and `^` prefixes), then decodes the package opcode, its
//! `PkgLength`, the element count, and the first two integer constants. Any
//! other byte sequence is ignored. A `_S5` hidden inside a string, a buffer, or
//! a method that the scanner does not execute is therefore either skipped by
//! the shape check or reported as absent, and the caller falls back to the
//! conventional values.
//!
//! # Limitations
//!
//! - `Name` must be the operation that defines `_S5`; an `Alias` or a value
//!   returned from a method is not followed.
//! - A package whose elements are references or expressions is rejected, as is
//!   a `Package` longer than 2^28 bytes.
//! - A method-local `Name (_S5, ...)` would be preferred if it appears before
//!   the root definition. Firmware that does this is out of spec; the kernel
//!   logs the values it used.

/// The two `SLP_TYP` values from the `_S5` package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleepTypes {
    /// `SLP_TYP` for PM1a.
    pub sleep_a: u16,
    /// `SLP_TYP` for PM1b (equal to `sleep_a` on single-block firmware).
    pub sleep_b: u16,
}

/// Name operator.
const NAME_OP: u8 = 0x08;
/// Root namespace prefix.
const ROOT_CHAR: u8 = 0x5C;
/// Parent namespace prefix.
const PARENT_CHAR: u8 = 0x5E;
/// `Package` operator.
const PACKAGE_OP: u8 = 0x12;
/// `VarPackage` operator.
const VAR_PACKAGE_OP: u8 = 0x13;

/// Find the `_S5` package and return its two sleep-type values.
///
/// Returns `None` when the stream has no well-formed definition. The caller
/// must keep its conventional fallback: a missing `_S5` is common in minimal
/// firmware and is not an error.
pub fn find_s5(aml: &[u8]) -> Option<SleepTypes> {
    let mut index = 0;
    while index + 5 <= aml.len() {
        if aml[index] != NAME_OP {
            index += 1;
            continue;
        }
        let mut cursor = index + 1;
        if aml.get(cursor) == Some(&ROOT_CHAR) {
            cursor += 1;
        }
        // Parent prefixes are legal in a name path but pointless for `_S5`;
        // accept up to two so a nested definition is not rejected outright.
        let mut parents = 0;
        while aml.get(cursor) == Some(&PARENT_CHAR) && parents < 2 {
            cursor += 1;
            parents += 1;
        }
        if aml.get(cursor..cursor + 4) == Some(b"_S5_") {
            if let Some(types) = parse_package(&aml[cursor + 4..]) {
                return Some(types);
            }
        }
        index += 1;
    }
    None
}

/// Decode the element that follows the name segment.
fn parse_package(bytes: &[u8]) -> Option<SleepTypes> {
    let op = *bytes.first()?;
    if op != PACKAGE_OP && op != VAR_PACKAGE_OP {
        return None;
    }
    let (package_len, length_bytes) = parse_pkg_length(bytes, 1)?;
    let end = 1usize.checked_add(package_len)?;
    if end > bytes.len() || end <= 1 + length_bytes {
        return None;
    }
    let mut cursor = 1 + length_bytes;
    let count = if op == PACKAGE_OP {
        let count = usize::from(*bytes.get(cursor)?);
        cursor += 1;
        count
    } else {
        let (count, used) = parse_integer(bytes, cursor)?;
        cursor += used;
        usize::try_from(count).ok()?
    };
    if count < 2 || cursor > end {
        return None;
    }

    let mut values = [0u16; 2];
    for value in &mut values {
        let (raw, used) = parse_integer(&bytes[..end], cursor)?;
        if raw > u64::from(u16::MAX) {
            return None;
        }
        *value = raw as u16;
        cursor += used;
    }
    Some(SleepTypes {
        sleep_a: values[0],
        sleep_b: values[1],
    })
}

/// Decode an AML `PkgLength`.
///
/// The value includes the length bytes themselves. The top two bits of the
/// first byte select how many continuation bytes follow.
fn parse_pkg_length(bytes: &[u8], offset: usize) -> Option<(usize, usize)> {
    let first = *bytes.get(offset)?;
    let extra = usize::from(first >> 6);
    let length_bytes = extra + 1;
    if offset.checked_add(length_bytes)? > bytes.len() {
        return None;
    }
    let mut length = usize::from(first & 0x3F);
    for index in 0..extra {
        length |= usize::from(*bytes.get(offset + 1 + index)?) << (4 + 8 * index);
    }
    Some((length, length_bytes))
}

/// Decode one integer constant, returning its value and encoded size.
fn parse_integer(bytes: &[u8], offset: usize) -> Option<(u64, usize)> {
    let op = *bytes.get(offset)?;
    match op {
        0x00 => Some((0, 1)), // Zero
        0x01 => Some((1, 1)), // One
        0x0A => Some((u64::from(*bytes.get(offset + 1)?), 2)),
        0x0B => {
            let raw = bytes.get(offset + 1..offset + 3)?;
            Some((u64::from(u16::from_le_bytes([raw[0], raw[1]])), 3))
        }
        0x0C => {
            let raw = bytes.get(offset + 1..offset + 5)?;
            Some((
                u64::from(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])),
                5,
            ))
        }
        0x0E => {
            let raw = bytes.get(offset + 1..offset + 9)?;
            Some((
                u64::from_le_bytes([
                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                ]),
                9,
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// `Name (_S5, Package (n) { elements })` with a one-byte PkgLength.
    fn simple(elements: &[u8]) -> Vec<u8> {
        let mut body = std::vec![0x12u8];
        let package_len = elements.len() + 2; // length byte + count byte + elements
        body.push(package_len as u8); // includes itself
        body.push(2u8); // NumElements: a SLP_TYP package always has two
        body.extend_from_slice(elements);
        body
    }

    fn name(body: &[u8]) -> Vec<u8> {
        let mut aml = std::vec![NAME_OP];
        aml.extend_from_slice(b"_S5_");
        aml.extend_from_slice(body);
        aml
    }

    #[test]
    fn decodes_the_common_qemu_shape() {
        let aml = name(&simple(&[0x0A, 0x05, 0x0A, 0x05]));
        assert_eq!(
            find_s5(&aml),
            Some(SleepTypes {
                sleep_a: 5,
                sleep_b: 5
            })
        );
    }

    #[test]
    fn accepts_zero_one_and_wider_integers() {
        let aml = name(&simple(&[0x00, 0x01]));
        assert_eq!(
            find_s5(&aml),
            Some(SleepTypes {
                sleep_a: 0,
                sleep_b: 1
            })
        );

        let aml = name(&simple(&[0x0B, 0x04, 0x02, 0x0C, 0x03, 0x00, 0x00, 0x00]));
        assert_eq!(
            find_s5(&aml),
            Some(SleepTypes {
                sleep_a: 0x0204,
                sleep_b: 3
            })
        );

        let elements = [0x0E, 7, 0, 0, 0, 0, 0, 0, 0, 0x0A, 8];
        let aml = name(&simple(&elements));
        assert_eq!(
            find_s5(&aml),
            Some(SleepTypes {
                sleep_a: 7,
                sleep_b: 8
            })
        );
    }

    #[test]
    fn accepts_a_root_prefixed_name() {
        let mut aml = std::vec![NAME_OP, ROOT_CHAR];
        aml.extend_from_slice(b"_S5_");
        aml.extend_from_slice(&simple(&[0x0A, 0x05, 0x0A, 0x05]));
        assert_eq!(find_s5(&aml).map(|types| types.sleep_a), Some(5));
    }

    #[test]
    fn accepts_a_multi_byte_package_length() {
        // Build a package with 70 Zero elements so the length exceeds 0x3F.
        let mut elements = std::vec![0x00u8; 70];
        elements[0] = 0x0A;
        elements[1] = 0x05;
        elements[2] = 0x0A;
        elements[3] = 0x05;

        let package_len = elements.len() + 2;
        let mut body = std::vec![PACKAGE_OP];
        // Two-byte PkgLength: low 4 bits in the first byte, next byte << 4.
        body.push(0x40 | (package_len as u8 & 0x0F));
        body.push((package_len >> 4) as u8);
        body.push(elements.len() as u8);
        body.extend_from_slice(&elements);

        let aml = name(&body);
        assert_eq!(
            find_s5(&aml),
            Some(SleepTypes {
                sleep_a: 5,
                sleep_b: 5
            })
        );
    }

    #[test]
    fn decodes_a_variable_package() {
        let mut body = std::vec![VAR_PACKAGE_OP, 0x07, 0x0A, 0x02];
        body.extend_from_slice(&[0x0A, 0x05, 0x0A, 0x05]);
        let aml = name(&body);
        assert_eq!(
            find_s5(&aml),
            Some(SleepTypes {
                sleep_a: 5,
                sleep_b: 5
            })
        );
    }

    #[test]
    fn ignores_strings_and_unknown_names() {
        // A string that merely contains the text, and a different name.
        let mut aml = std::vec![0x0D];
        aml.extend_from_slice(b"_S5\0");
        aml.extend_from_slice(&name(&simple(&[0x0A, 5, 0x0A, 5])));
        assert_eq!(find_s5(&aml).map(|types| types.sleep_a), Some(5));

        let mut other = std::vec![NAME_OP];
        other.extend_from_slice(b"_S4_");
        other.extend_from_slice(&simple(&[0x0A, 4, 0x0A, 4]));
        assert_eq!(find_s5(&other), None);
        assert_eq!(find_s5(b""), None);
    }

    #[test]
    fn rejects_malformed_definitions() {
        // Name but no package.
        let mut aml = std::vec![NAME_OP];
        aml.extend_from_slice(b"_S5_");
        aml.push(0x0A);
        assert_eq!(find_s5(&aml), None);

        // A package with only one element.
        assert_eq!(find_s5(&name(&simple(&[0x0A, 5]))), None);

        // A package whose length runs past the end.
        let mut truncated = simple(&[0x0A, 5, 0x0A, 5]);
        truncated.pop();
        assert_eq!(find_s5(&name(&truncated)), None);

        // A value that cannot be a SLP_TYP.
        let mut wide = std::vec![PACKAGE_OP, 0x0C, 0x02, 0x0E];
        wide.extend_from_slice(&u64::MAX.to_le_bytes());
        wide.extend_from_slice(&[0x00]);
        assert_eq!(find_s5(&name(&wide)), None);
    }

    #[test]
    fn a_valid_definition_after_a_broken_one_is_found() {
        let mut aml = std::vec![NAME_OP];
        aml.extend_from_slice(b"_S5_");
        aml.push(0x0A); // not a package
        aml.extend_from_slice(&name(&simple(&[0x0A, 7, 0x0A, 7])));
        assert_eq!(find_s5(&aml).map(|types| types.sleep_a), Some(7));
    }
}
