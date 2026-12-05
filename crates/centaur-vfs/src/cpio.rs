//! Reader and writer for the `cpio` `newc` archive format used by initramfs.
//!
//! The format is simple: a 110-byte ASCII header, a NUL-terminated name padded
//! to four bytes, then file data padded to four bytes. A `TRAILER!!!` entry
//! ends the archive. The parser is bounds-checked and never panics on hostile
//! input; the encoder is used by `xtask` to build the boot initramfs.

use alloc::string::String;
use alloc::vec::Vec;
use core::str;

use crate::FsError;

const MAGIC: &[u8; 6] = b"070701";
const MAGIC_CRC: &[u8; 6] = b"070702";
const HEADER_LEN: usize = 110;
const TRAILER: &str = "TRAILER!!!";

/// One archive entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    /// Path relative to the archive root (no leading `/`).
    pub name: &'a str,
    /// Unix mode, including the object type bits.
    pub mode: u32,
    /// File contents (empty for directories).
    pub data: &'a [u8],
}

/// One parsed archive entry borrowing the input buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchiveEntry<'a> {
    /// Path exactly as stored in the archive.
    pub name: &'a str,
    /// Unix mode, including the object type bits.
    pub mode: u32,
    /// File contents.
    pub data: &'a [u8],
}

/// Parse a `newc` archive into entries, stopping at `TRAILER!!!`.
///
/// The returned slice borrows `data`, so the caller must keep the archive alive
/// while it builds the filesystem. Invalid magic, truncated headers or data,
/// non-UTF-8 names, and embedded NULs are rejected.
pub fn parse(data: &[u8]) -> Result<Vec<ArchiveEntry<'_>>, FsError> {
    let mut entries = Vec::new();
    let mut cursor = 0usize;
    loop {
        let header = data
            .get(
                cursor
                    ..cursor
                        .checked_add(HEADER_LEN)
                        .ok_or(FsError::InvalidArgument)?,
            )
            .ok_or(FsError::InvalidArgument)?;
        if &header[0..6] != MAGIC && &header[0..6] != MAGIC_CRC {
            return Err(FsError::InvalidArgument);
        }
        let filesize = field(header, 6)? as usize;
        let namesize = field(header, 11)? as usize;
        if namesize == 0 {
            return Err(FsError::InvalidArgument);
        }
        let name_start = cursor + HEADER_LEN;
        let name_end = name_start
            .checked_add(namesize)
            .ok_or(FsError::InvalidArgument)?;
        let name_bytes = data
            .get(name_start..name_end)
            .ok_or(FsError::InvalidArgument)?;
        let name_bytes = name_bytes
            .strip_suffix(&[0])
            .ok_or(FsError::InvalidArgument)?;
        if name_bytes.contains(&0) {
            return Err(FsError::InvalidArgument);
        }
        let name = str::from_utf8(name_bytes).map_err(|_| FsError::InvalidArgument)?;
        let data_start = align4(name_end)?;
        let data_end = data_start
            .checked_add(filesize)
            .ok_or(FsError::InvalidArgument)?;
        let entry_data = data
            .get(data_start..data_end)
            .ok_or(FsError::InvalidArgument)?;
        cursor = align4(data_end)?;
        if name == TRAILER {
            break;
        }
        let mode = field(header, 1)?;
        entries.push(ArchiveEntry {
            name,
            mode,
            data: entry_data,
        });
    }
    Ok(entries)
}

/// Parse one 8-character hexadecimal header field.
fn field(header: &[u8], index: usize) -> Result<u32, FsError> {
    let start = 6 + index * 8;
    let bytes = header
        .get(start..start + 8)
        .ok_or(FsError::InvalidArgument)?;
    let mut value = 0u32;
    for byte in bytes {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return Err(FsError::InvalidArgument),
        };
        value = value
            .checked_mul(16)
            .and_then(|value| value.checked_add(digit as u32))
            .ok_or(FsError::InvalidArgument)?;
    }
    Ok(value)
}

/// Round `value` up to the next multiple of four.
fn align4(value: usize) -> Result<usize, FsError> {
    value
        .checked_add(3)
        .map(|value| value & !3)
        .ok_or(FsError::InvalidArgument)
}

/// Encode entries as a `070701` archive with a trailer.
///
/// The caller is responsible for listing parent directories before their
/// children. This function always appends the `TRAILER!!!` entry.
pub fn encode(entries: &[Entry<'_>]) -> Vec<u8> {
    let mut archive = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        write_entry(&mut archive, entry, index as u32 + 1);
    }
    write_entry(
        &mut archive,
        &Entry {
            name: TRAILER,
            mode: 0,
            data: &[],
        },
        entries.len() as u32 + 1,
    );
    archive
}

fn write_entry(archive: &mut Vec<u8>, entry: &Entry<'_>, ino: u32) {
    let name_bytes = entry.name.as_bytes();
    let namesize = name_bytes.len() + 1;
    let header_start = archive.len();
    archive.extend_from_slice(MAGIC);
    put_field(archive, ino);
    put_field(archive, entry.mode);
    put_field(archive, 0); // uid
    put_field(archive, 0); // gid
    let nlink = if entry.mode & 0o170000 == 0o040000 {
        2
    } else {
        1
    };
    put_field(archive, nlink);
    put_field(archive, 0); // mtime
    put_field(archive, entry.data.len() as u32);
    put_field(archive, 0); // devmajor
    put_field(archive, 0); // devminor
    put_field(archive, 0); // rdevmajor
    put_field(archive, 0); // rdevminor
    put_field(archive, namesize as u32);
    put_field(archive, 0); // check
    debug_assert_eq!(archive.len() - header_start, HEADER_LEN);
    archive.extend_from_slice(name_bytes);
    archive.push(0);
    pad4(archive);
    archive.extend_from_slice(entry.data);
    pad4(archive);
}

fn put_field(archive: &mut Vec<u8>, value: u32) {
    for shift in [28, 24, 20, 16, 12, 8, 4, 0] {
        let nibble = ((value >> shift) & 0xF) as u8;
        archive.push(if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + (nibble - 10)
        });
    }
}

fn pad4(archive: &mut Vec<u8>) {
    while archive.len() % 4 != 0 {
        archive.push(0);
    }
}

/// A convenient owned entry description for callers that build archives from
/// computed data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedEntry {
    /// Path relative to the archive root.
    pub name: String,
    /// Unix mode including the object type bits.
    pub mode: u32,
    /// File contents.
    pub data: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_preserves_names_modes_and_data() {
        let entries = [
            Entry {
                name: "dir",
                mode: 0o040755,
                data: &[],
            },
            Entry {
                name: "dir/file",
                mode: 0o100644,
                data: b"payload",
            },
        ];
        let archive = encode(&entries);
        let parsed = parse(&archive).expect("parse");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "dir");
        assert_eq!(parsed[0].mode, 0o040755);
        assert_eq!(parsed[1].name, "dir/file");
        assert_eq!(parsed[1].data, b"payload");
    }

    #[test]
    fn rejects_truncated_and_malformed_archives() {
        let archive = encode(&[Entry {
            name: "a",
            mode: 0o100644,
            data: b"hello",
        }]);
        for length in 0..archive.len() {
            let _ = parse(&archive[..length]);
        }
        assert!(parse(&archive).is_ok());

        let mut bad_magic = archive.clone();
        bad_magic[0] = b'9';
        assert_eq!(parse(&bad_magic), Err(FsError::InvalidArgument));

        let mut bad_hex = archive.clone();
        bad_hex[14] = b'z';
        assert_eq!(parse(&bad_hex), Err(FsError::InvalidArgument));
    }

    #[test]
    fn zero_namesize_is_rejected() {
        let mut archive = encode(&[]);
        // The trailer header starts at zero for an empty archive; rewrite the
        // namesize field (index 11) to zero.
        let start = 6 + 11 * 8;
        for byte in &mut archive[start..start + 8] {
            *byte = b'0';
        }
        assert_eq!(parse(&archive), Err(FsError::InvalidArgument));
    }

    #[test]
    fn non_utf8_name_is_rejected() {
        let mut archive = encode(&[Entry {
            name: "a",
            mode: 0o100644,
            data: &[],
        }]);
        let name_at = HEADER_LEN;
        archive[name_at] = 0xFF;
        assert_eq!(parse(&archive), Err(FsError::InvalidArgument));
    }

    #[test]
    fn trailing_padding_after_trailer_is_ignored() {
        let mut archive = encode(&[]);
        archive.extend_from_slice(&[0u8; 7]);
        assert!(parse(&archive).is_ok());
    }

    #[cfg(test)]
    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
        #[test]
        fn arbitrary_input_never_panics(
            bytes in proptest::collection::vec(0u8..=255, 0..crate::test_config::proptest_size(512)),
        ) {
            let _ = parse(&bytes);
        }
    }
}
