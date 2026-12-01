//! `carc`: a small uncompressed CentaurOS archive.
//!
//! Format: the magic `CARC1\0`, then repeated entries
//! `u32 name_len | u32 size | u32 mode | name | data`, terminated by a zero
//! `name_len`. Names are relative and may not contain `..`, so extraction
//! cannot escape the destination.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use centaurlib::fs::{Dir, File};
use centaurlib::sys;

use crate::util;

const MAGIC: &[u8; 6] = b"CARC1\0";

fn write_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_file(path: &str, limit: usize) -> Vec<u8> {
    match util::open(path) {
        Ok(file) => match file.read_to_end(limit) {
            Ok(data) => data,
            Err(error) => util::fail(&format!("{path}: {error}")),
        },
        Err(error) => util::fail(&format!("{path}: {error}")),
    }
}

fn collect(path: &str, out: &mut Vec<(String, Vec<u8>)>) {
    let absolute = util::resolve(path);
    let rel = util::relative(&absolute);
    if let Ok(mut dir) = Dir::open(util::root(), &rel) {
        if let Ok(entries) = dir.read_entries() {
            for entry in entries {
                let child = if path.ends_with('/') {
                    format!("{path}{}", entry.name)
                } else {
                    format!("{path}/{}", entry.name)
                };
                collect(&child, out);
            }
        }
        return;
    }
    let name = absolute.trim_start_matches('/').to_string();
    if name.is_empty() {
        return;
    }
    let data = read_file(&absolute, util::MAX_FILE);
    out.push((name, data));
}

fn create(archive: &str, paths: &[String], append: bool) {
    let mut entries = Vec::new();
    for path in paths {
        collect(path, &mut entries);
    }
    let root = util::root();
    let rel = util::relative(&util::resolve(archive));
    let file = match File::create(root, &rel) {
        Ok(file) => file,
        Err(error) => util::fail(&format!("{archive}: {error}")),
    };
    if append {
        // Overwrite the previous zero terminator. A write-only handle cannot
        // `stat`, so ask the cursor for the end offset.
        let end = sys::seek(file.handle(), 0, centaur_abi::SEEK_END);
        if end < 4 {
            util::fail("carc: not a CARC archive");
        }
        let _ = file.seek((end - 4) as u64);
    } else {
        if file.write_all(MAGIC).is_err() {
            util::fail("carc: write failed");
        }
    }
    for (name, data) in entries {
        if !safe_name(&name) {
            util::fail(&format!("carc: unsafe name `{name}`"));
        }
        let mut header = Vec::new();
        write_u32(&mut header, name.len() as u32);
        write_u32(&mut header, data.len() as u32);
        write_u32(&mut header, 0o644);
        header.extend_from_slice(name.as_bytes());
        if file.write_all(&header).is_err() || file.write_all(&data).is_err() {
            util::fail("carc: write failed");
        }
    }
    let mut terminator = Vec::new();
    write_u32(&mut terminator, 0);
    let _ = file.write_all(&terminator);
}

fn parse(archive: &str) -> Vec<(String, u32, Vec<u8>)> {
    let bytes = read_file(archive, util::MAX_FILE);
    if bytes.get(..6) != Some(&MAGIC[..]) {
        util::fail("carc: not a CARC archive");
    }
    let mut offset = 6usize;
    let mut entries = Vec::new();
    while let Some(name_len) = read_u32(&bytes, offset) {
        offset += 4;
        if name_len == 0 {
            break;
        }
        let Some(size) = read_u32(&bytes, offset) else {
            util::fail("carc: truncated entry");
        };
        offset += 4;
        let Some(mode) = read_u32(&bytes, offset) else {
            util::fail("carc: truncated entry");
        };
        offset += 4;
        let name_len = name_len as usize;
        let size = size as usize;
        let Some(name_bytes) = bytes.get(offset..offset + name_len) else {
            util::fail("carc: truncated name");
        };
        let name = match core::str::from_utf8(name_bytes) {
            Ok(name) => String::from(name),
            Err(_) => util::fail("carc: non-UTF-8 name"),
        };
        if !safe_name(&name) {
            util::fail("carc: unsafe name in archive");
        }
        offset += name_len;
        let Some(data) = bytes.get(offset..offset + size) else {
            util::fail("carc: truncated data");
        };
        entries.push((name, mode, data.to_vec()));
        offset += size;
    }
    entries
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && name
            .split('/')
            .all(|component| component != ".." && !component.is_empty())
}

fn list(archive: &str) {
    let entries = parse(archive);
    if util::structured() {
        let rows = entries
            .iter()
            .map(|(name, mode, data)| {
                alloc::vec![
                    centaur_shell_core::value::Value::Str(name.clone()),
                    centaur_shell_core::value::Value::Size(data.len() as u64),
                    centaur_shell_core::value::Value::Int(*mode as i64),
                ]
            })
            .collect();
        util::emit_rows(&["name", "size", "mode"], rows);
        return;
    }
    for (name, mode, data) in entries {
        util::out(&format!("{mode:o} {:>9} {name}\n", data.len()));
    }
}

fn mkdirs(path: &str) {
    let root = util::root();
    let mut built = String::new();
    for component in path.split('/') {
        if component.is_empty() {
            continue;
        }
        if !built.is_empty() {
            built.push('/');
        }
        built.push_str(component);
        if sys::mkdir(root, built.as_bytes()) < 0 {
            // EEXIST is fine; a real error surfaces on file creation.
        }
    }
}

fn extract(archive: &str, destination: &str) {
    let entries = parse(archive);
    let destination = destination.trim_start_matches('/');
    for (name, _mode, data) in entries {
        let path = if destination.is_empty() {
            name.clone()
        } else {
            format!("{destination}/{name}")
        };
        if let Some((parents, _)) = path.rsplit_once('/') {
            mkdirs(parents);
        }
        let root = util::root();
        let rel = util::relative(&util::resolve(&path));
        match File::create(root, &rel) {
            Ok(file) => {
                if file.write_all(&data).is_err() {
                    util::fail(&format!("carc: write {path}"));
                }
            }
            Err(error) => util::fail(&format!("carc: create {path}: {error}")),
        }
    }
}

/// Entry point.
pub fn main() {
    util::maybe_help("carc");
    let argv = util::args();
    let Some(command) = argv.get(1).map(String::as_str) else {
        util::fail("usage: carc create|append|list|extract ARCHIVE [PATH...]");
    };
    let Some(archive) = argv.get(2).map(String::as_str) else {
        util::fail("carc: need an archive path");
    };
    match command {
        "create" => {
            if argv.len() < 4 {
                util::fail("usage: carc create ARCHIVE PATH...");
            }
            create(archive, &argv[3..], false);
        }
        "append" => {
            if argv.len() < 4 {
                util::fail("usage: carc append ARCHIVE PATH...");
            }
            create(archive, &argv[3..], true);
        }
        "list" => list(archive),
        "extract" => extract(archive, argv.get(3).map(String::as_str).unwrap_or("")),
        other => util::fail(&format!("carc: unknown command `{other}`")),
    }
}
