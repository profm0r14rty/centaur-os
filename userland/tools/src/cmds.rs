//! Implementations of the core utilities.
//!
//! Every utility is a small function over capability handles. They emit aligned
//! ASCII tables on a terminal and tab-separated structured rows when piped, so
//! the shell can turn their output back into typed values.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use centaur_shell_core::value::{format_duration, format_size};
use centaurlib::fs::{Dir, File};
use centaurlib::{sys, Error};

use crate::keys::KeyMapper;
use crate::util;

/// Return the last path component.
fn basename(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .to_string()
}

/// List files and directories.
pub mod ls {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        let root = util::root();
        let targets: Vec<String> = if argv.len() > 1 {
            argv[1..].to_vec()
        } else {
            vec![util::cwd()]
        };
        let mut rows = Vec::new();
        for target in targets {
            let absolute = util::resolve(&target);
            let rel = util::relative(&absolute);
            let Ok(file) = File::open(root, &rel) else {
                util::fail(&format!("cannot open {target}"));
            };
            let Ok(stat) = file.stat() else {
                util::fail(&format!("cannot stat {target}"));
            };
            if stat.kind == centaur_abi::FILE_KIND_DIRECTORY {
                drop(file);
                let Ok(mut dir) = Dir::open(root, &rel) else {
                    util::fail(&format!("cannot read {target}"));
                };
                let handle = dir.handle();
                match dir.read_entries() {
                    Ok(entries) => {
                        for entry in entries {
                            rows.push(util::entry_row(handle, &entry));
                        }
                    }
                    Err(error) => util::fail(&format!("readdir: {error}")),
                }
            } else {
                rows.push(vec![
                    basename(&absolute),
                    String::from("file"),
                    format_size(stat.size),
                ]);
            }
        }
        rows.sort_by(|left, right| left[0].cmp(&right[0]));
        util::emit_table(&["name", "type", "size"], rows);
    }
}

/// Print file contents.
pub mod cat {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        if argv.len() < 2 {
            util::fail("usage: cat FILE...");
        }
        for path in &argv[1..] {
            match util::open(path) {
                Ok(file) => match file.read_to_end(util::MAX_FILE) {
                    Ok(data) => util::out_bytes(&data),
                    Err(error) => util::fail(&format!("{path}: {error}")),
                },
                Err(error) => util::fail(&format!("{path}: {error}")),
            }
        }
    }
}

/// Print arguments.
pub mod echo {
    /// Entry point.
    pub fn main() {
        let argv = crate::util::args();
        crate::util::out(&argv[1..].join(" "));
        crate::util::out("\n");
    }
}

/// Create directories.
pub mod mkdir {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        if argv.len() < 2 {
            util::fail("usage: mkdir DIR...");
        }
        for path in &argv[1..] {
            let absolute = util::resolve(path);
            let rel = util::relative(&absolute);
            if sys::mkdir(util::root(), rel.as_bytes()) < 0 {
                util::fail(&format!("mkdir {path}"));
            }
        }
    }
}

/// Remove files and empty directories.
pub mod rm {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        if argv.len() < 2 {
            util::fail("usage: rm PATH...");
        }
        for path in &argv[1..] {
            let absolute = util::resolve(path);
            let rel = util::relative(&absolute);
            if sys::unlink(util::root(), rel.as_bytes()) < 0 {
                util::fail(&format!("rm {path}"));
            }
        }
    }
}

/// Copy one file.
fn copy_file(source: &str, destination: &str) {
    let data = match util::open(source) {
        Ok(file) => match file.read_to_end(util::MAX_FILE) {
            Ok(data) => data,
            Err(error) => util::fail(&format!("{source}: {error}")),
        },
        Err(error) => util::fail(&format!("{source}: {error}")),
    };
    let absolute = util::resolve(destination);
    let rel = util::relative(&absolute);
    match File::create(util::root(), &rel) {
        Ok(file) => {
            if let Err(error) = file.write_all(&data) {
                util::fail(&format!("{destination}: {error}"));
            }
        }
        Err(error) => util::fail(&format!("{destination}: {error}")),
    }
}

/// Copy files.
pub mod cp {
    /// Entry point.
    pub fn main() {
        let argv = crate::util::args();
        if argv.len() != 3 {
            crate::util::fail("usage: cp SOURCE DEST");
        }
        super::copy_file(&argv[1], &argv[2]);
    }
}

/// Move files with the capability-relative rename syscall.
pub mod mv {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        if argv.len() != 3 {
            util::fail("usage: mv SOURCE DEST");
        }
        let root = util::root();
        let source = util::resolve(&argv[1]);
        let source = util::relative(&source);
        let target = util::resolve(&argv[2]);
        let target = util::relative(&target);
        if sys::rename(root, source.as_bytes(), root, target.as_bytes()) == 0 {
            return;
        }
        // Cross-filesystem move: copy, then unlink only after the copy worked.
        super::copy_file(&argv[1], &argv[2]);
        if sys::unlink(root, source.as_bytes()) < 0 {
            util::fail(&format!("mv: cannot remove {}", argv[1]));
        }
    }
}

/// Print metadata.
pub mod stat {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        if argv.len() < 2 {
            util::fail("usage: stat PATH...");
        }
        let mut rows = Vec::new();
        for path in &argv[1..] {
            let absolute = util::resolve(path);
            match File::open(util::root(), &util::relative(&absolute)) {
                Ok(file) => match file.stat() {
                    Ok(stat) => rows.push(vec![
                        basename(&absolute),
                        stat.size.to_string(),
                        util::kind_name(stat.kind).to_string(),
                        alloc::format!("{:o}", stat.mode),
                        stat.ino.to_string(),
                    ]),
                    Err(error) => util::fail(&format!("stat {path}: {error}")),
                },
                Err(error) => util::fail(&format!("{path}: {error}")),
            }
        }
        util::emit_table(&["name", "size", "type", "mode", "ino"], rows);
    }
}

/// Decode a little-endian `u32`.
fn le_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Decode a little-endian `u64`.
fn le_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

/// List processes.
pub mod ps {
    use super::*;

    /// Entry point.
    pub fn main() {
        let count = sys::process_count();
        let mut rows = Vec::new();
        let mut buffer = [0u8; 256];
        for index in 0..count.max(0) as u64 {
            let result = sys::process_info(index, &mut buffer);
            if result < 0 {
                continue;
            }
            let result = result as usize;
            if result < 16 {
                continue;
            }
            let pid = le_u64(&buffer, 0);
            let state = le_u32(&buffer, 8);
            let name_len = le_u32(&buffer, 12) as usize;
            let name_end = (16 + name_len).min(result).min(buffer.len());
            let name = core::str::from_utf8(&buffer[16..name_end]).unwrap_or("?");
            rows.push(vec![
                pid.to_string(),
                if state == centaur_abi::PROCESS_STATE_ZOMBIE {
                    String::from("zombie")
                } else {
                    String::from("running")
                },
                String::from(name),
            ]);
        }
        util::emit_table(&["pid", "state", "name"], rows);
    }
}

/// Show physical memory.
pub mod free {
    use super::*;

    /// Entry point.
    pub fn main() {
        match sys::memory_info() {
            Some(memory) => {
                let used = memory.total_bytes.saturating_sub(memory.free_bytes);
                if util::structured() {
                    util::out("total\tfree\tused\n");
                    util::out(&alloc::format!(
                        "{}\t{}\t{}\n",
                        memory.total_bytes,
                        memory.free_bytes,
                        used
                    ));
                } else {
                    util::out(&alloc::format!(
                        "total {:<10} free {:<10} used {}\n",
                        format_size(memory.total_bytes),
                        format_size(memory.free_bytes),
                        format_size(used)
                    ));
                }
            }
            None => util::fail("memory information unavailable"),
        }
    }
}

/// Show uptime.
pub mod uptime {
    /// Entry point.
    pub fn main() {
        let nanos = centaurlib::sys::uptime_ns();
        if nanos < 0 {
            crate::util::fail("uptime unavailable");
        }
        let seconds = nanos as u64 / 1_000_000_000;
        let hundredths = (nanos as u64 / 10_000_000) % 100;
        crate::util::out(&alloc::format!("up {seconds}.{hundredths:02}s\n"));
    }
}

/// Print the kernel version.
pub mod uname {
    /// Entry point.
    pub fn main() {
        let mut buffer = [0u8; 128];
        let count = centaurlib::sys::version(&mut buffer);
        if count < 0 {
            crate::util::fail("version unavailable");
        }
        let text = core::str::from_utf8(&buffer[..count as usize]).unwrap_or("CentaurOS");
        crate::util::out(text);
        crate::util::out("\n");
    }
}

/// Print the kernel's hardware report.
pub mod hwinfo {
    /// Entry point.
    pub fn main() {
        let mut buffer = alloc::vec![0u8; 8192];
        let count = centaurlib::sys::hwinfo(&mut buffer);
        if count < 0 {
            crate::util::fail("hwinfo unavailable");
        }
        let text = core::str::from_utf8(&buffer[..count as usize]).unwrap_or("");
        crate::util::out(text);
    }
}

/// Print the wall clock.
pub mod date {
    /// Entry point.
    pub fn main() {
        match centaurlib::sys::wall_clock() {
            Some(clock) => crate::util::out(&alloc::format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}\n",
                clock.year,
                clock.month,
                clock.day,
                clock.hour,
                clock.minute,
                clock.second
            )),
            None => crate::util::fail("RTC unavailable"),
        }
    }
}

/// Clear the screen.
pub mod clear {
    /// Entry point.
    pub fn main() {
        crate::util::out("\x1b[2J\x1b[H");
    }
}

/// Hex dump files.
pub mod hexdump {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        if argv.len() < 2 {
            util::fail("usage: hexdump FILE");
        }
        let data = match util::open(&argv[1]) {
            Ok(file) => match file.read_to_end(util::MAX_FILE) {
                Ok(data) => data,
                Err(error) => util::fail(&format!("{}: {error}", argv[1])),
            },
            Err(error) => util::fail(&format!("{}: {error}", argv[1])),
        };
        let mut offset = 0usize;
        while offset < data.len() {
            let line = &data[offset..(offset + 16).min(data.len())];
            let mut hex = String::new();
            for index in 0..16 {
                if let Some(byte) = line.get(index) {
                    hex.push_str(&alloc::format!("{byte:02x} "));
                } else {
                    hex.push_str("   ");
                }
            }
            let mut ascii = String::new();
            for byte in line {
                ascii.push(if (0x20..0x7f).contains(byte) {
                    *byte as char
                } else {
                    '.'
                });
            }
            util::out(&alloc::format!("{offset:08x}  {hex} |{ascii}|\n"));
            offset += 16;
        }
    }
}

/// CentaurFS snapshot management.
pub mod snapshot {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        let root = util::root();
        let action = argv.get(1).map(String::as_str).unwrap_or("list");
        match action {
            "list" => {
                let mut buffer = [0u8; 4096];
                let count = sys::snapshot_list(root, &mut buffer);
                if count < 0 {
                    util::fail("snapshots unavailable on this filesystem");
                }
                let text = core::str::from_utf8(&buffer[..count as usize]).unwrap_or("");
                for line in text.lines().filter(|line| !line.is_empty()) {
                    util::out(&alloc::format!("{line}\n"));
                }
            }
            "create" | "rollback" | "delete" => {
                let Some(name) = argv.get(2) else {
                    util::fail("usage: snapshot create|rollback|delete NAME");
                };
                let result = match action {
                    "create" => sys::snapshot_create(root, name.as_bytes()),
                    "rollback" => sys::snapshot_rollback(root, name.as_bytes()),
                    _ => sys::snapshot_delete(root, name.as_bytes()),
                };
                if result < 0 {
                    util::fail(&format!("snapshot {action} {name} failed"));
                }
                util::out(&alloc::format!("snapshot {action} {name}: ok\n"));
            }
            other => util::fail(&format!("unknown snapshot action `{other}`")),
        }
    }
}

/// Power off.
pub mod shutdown {
    /// Entry point.
    pub fn main() {
        crate::util::power_off();
    }
}

/// Reboot.
pub mod reboot {
    /// Entry point.
    pub fn main() {
        crate::util::reset();
    }
}

/// A small full-screen text editor.
pub mod ed {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        if argv.len() < 2 {
            util::fail("usage: ed FILE");
        }
        let path = &argv[1];
        let mut lines: Vec<String> = match util::open(path) {
            Ok(file) => match file.read_to_end(util::MAX_FILE) {
                Ok(data) => core::str::from_utf8(&data)
                    .unwrap_or("")
                    .lines()
                    .map(String::from)
                    .collect(),
                Err(_) => Vec::new(),
            },
            Err(_) => Vec::new(),
        };
        if lines.is_empty() {
            lines.push(String::new());
        }
        let input = match centaurlib::args::env_u64("CENTAUR_INPUT") {
            Some(handle) => handle,
            None => util::fail("ed: no input capability"),
        };
        let mut row = 0usize;
        let mut column = 0usize;
        let mut modified = false;
        let mut mapper = KeyMapper::new();
        loop {
            draw(&lines, row, column, path, modified);
            let mut events = [centaur_abi::InputEvent::default(); 16];
            let count = sys::input_read(input, &mut events);
            if count <= 0 {
                sys::sleep_ns(20_000_000);
                continue;
            }
            let mut quit = false;
            for event in &events[..count as usize] {
                let Some(key) = mapper.translate(event) else {
                    continue;
                };
                match key {
                    centaur_shell_core::Key::CtrlC => quit = true,
                    centaur_shell_core::Key::CtrlD => quit = true,
                    centaur_shell_core::Key::CtrlE => save(path, &lines),
                    centaur_shell_core::Key::Enter => {
                        let tail = lines[row].split_off(column);
                        lines.insert(row + 1, tail);
                        row += 1;
                        column = 0;
                        modified = true;
                    }
                    centaur_shell_core::Key::Backspace => {
                        if column > 0 {
                            lines[row].remove(column - 1);
                            column -= 1;
                            modified = true;
                        } else if row > 0 {
                            let current = lines.remove(row);
                            row -= 1;
                            column = lines[row].len();
                            lines[row].push_str(&current);
                            modified = true;
                        }
                    }
                    centaur_shell_core::Key::Delete => {
                        if column < lines[row].len() {
                            lines[row].remove(column);
                            modified = true;
                        }
                    }
                    centaur_shell_core::Key::Left => column = column.saturating_sub(1),
                    centaur_shell_core::Key::Right => column = (column + 1).min(lines[row].len()),
                    centaur_shell_core::Key::Up => row = row.saturating_sub(1),
                    centaur_shell_core::Key::Down => {
                        if row + 1 < lines.len() {
                            row += 1;
                        }
                    }
                    centaur_shell_core::Key::Home => column = 0,
                    centaur_shell_core::Key::End => column = lines[row].len(),
                    centaur_shell_core::Key::Char(character) => {
                        lines[row].insert(column, character);
                        column += 1;
                        modified = true;
                    }
                    _ => {}
                }
                column = column.min(lines[row].len());
            }
            if quit {
                if modified {
                    save(path, &lines);
                }
                break;
            }
        }
        util::out("\x1b[2J\x1b[H");
    }

    /// Draw the buffer and status line.
    fn draw(lines: &[String], row: usize, column: usize, path: &str, modified: bool) {
        let mut screen = String::from("\x1b[2J\x1b[H");
        for (index, line) in lines.iter().enumerate() {
            if index == row {
                screen.push('>');
            } else {
                screen.push(' ');
            }
            screen.push_str(line);
            screen.push('\n');
        }
        screen.push_str(&alloc::format!(
            "-- ed {path} row {} col {}{} | Ctrl-E save  Ctrl-C quit --\n",
            row + 1,
            column + 1,
            if modified { " [modified]" } else { "" }
        ));
        util::out(&screen);
    }

    /// Write the buffer back.
    fn save(path: &str, lines: &[String]) {
        let mut text = String::new();
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        let absolute = util::resolve(path);
        let rel = util::relative(&absolute);
        if let Ok(file) = File::create(util::root(), &rel) {
            let _ = sys::seek(file.handle(), 0, centaur_abi::SEEK_SET);
            let _ = file.write_all(text.as_bytes());
        }
    }
}

/// A neofetch-style system summary.
pub mod centaurfetch {
    use super::*;

    /// Entry point.
    pub fn main() {
        let mut version = [0u8; 128];
        let version_len = centaurlib::sys::version(&mut version).max(0) as usize;
        let version = core::str::from_utf8(&version[..version_len]).unwrap_or("CentaurOS");
        let uptime = centaurlib::sys::uptime_ns().max(0) as u64;
        let memory = centaurlib::sys::memory_info();
        let processes = centaurlib::sys::process_count().max(0);
        let clock = centaurlib::sys::wall_clock();
        let boot = if let Some(clock) = clock {
            alloc::format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                clock.year,
                clock.month,
                clock.day,
                clock.hour,
                clock.minute,
                clock.second
            )
        } else {
            String::from("unknown")
        };

        let logo = [
            "      /\\      ",
            "     /  \\     ",
            "    / /\\ \\    ",
            "   / /  \\ \\   ",
            "  /_/    \\_\\  ",
            "   CENTAUR   ",
        ];
        let mut info = Vec::new();
        info.push(String::from(version));
        info.push(alloc::format!("uptime   {}", format_duration(uptime)));
        if let Some(memory) = memory {
            let used = memory.total_bytes.saturating_sub(memory.free_bytes);
            info.push(alloc::format!(
                "memory   {} / {}",
                format_size(used),
                format_size(memory.total_bytes)
            ));
        }
        info.push(String::from("cpu      x86_64"));
        info.push(alloc::format!("procs    {processes}"));
        info.push(alloc::format!("boot     {boot}"));
        for (index, line) in logo.iter().enumerate() {
            let right = info.get(index).map(String::as_str).unwrap_or("");
            util::out(&alloc::format!("{line}  {right}\n"));
        }
        for line in info.iter().skip(logo.len()) {
            util::out(&alloc::format!(
                "{:width$}  {line}\n",
                "",
                width = logo[0].len()
            ));
        }
    }
}

/// The log service: forwards channel messages to the kernel console.
pub mod logd {
    use super::*;

    /// Entry point.
    pub fn main() {
        let handle = match centaurlib::args::env_u64("CENTAUR_LOGD") {
            Some(handle) => handle,
            None => util::fail("logd: CENTAUR_LOGD missing"),
        };
        let mut buffer = [0u8; centaur_abi::CHANNEL_MAX_BYTES as usize];
        let mut handles = [0u64; 8];
        loop {
            let count = sys::channel_recv(handle, &mut buffer, &mut handles, 0);
            if count < 0 {
                let error = Error::from_ret(count);
                if error == Error::EPIPE || error == Error::EAGAIN {
                    break;
                }
                break;
            }
            if count == 0 {
                break;
            }
            let _ = sys::debug_write(&buffer[..count as usize]);
        }
        let _ = sys::cap_drop(handle);
        centaurlib::exit(0);
    }
}

/// Print the kernel log ring.
///
/// The ring keeps the newest logger records even while the boot splash owns the
/// framebuffer, so a record that never appeared on screen is still available.
pub mod logcat {
    use super::*;

    /// Entry point.
    pub fn main() {
        let mut buffer = alloc::vec![0u8; 16 * 1024];
        let count = sys::info(centaur_abi::INFO_LOG_RING, 0, &mut buffer);
        if count < 0 {
            util::fail(&alloc::format!(
                "logcat: cannot read kernel log ring: {}",
                Error::from_ret(count)
            ));
        }
        util::out("logcat: kernel log ring\n");
        let text = core::str::from_utf8(&buffer[..count as usize])
            .unwrap_or("logcat: ring contained invalid UTF-8\n");
        util::out(text);
        centaurlib::exit(0);
    }
}

/// Capability-policy test application.
#[cfg(feature = "selftest")]
pub mod captest {
    use super::*;

    /// Entry point.
    pub fn main() {
        let argv = util::args();
        let mut name = String::from("unnamed");
        let mut index = 1;
        while index < argv.len() {
            if argv[index] == "--name" {
                if let Some(value) = argv.get(index + 1) {
                    name = value.clone();
                }
                index += 2;
            } else {
                index += 1;
            }
        }
        let root = centaurlib::args::env_u64("CENTAUR_ROOT");
        let caps = match root {
            Some(handle) => {
                let info = sys::cap_info(handle);
                if info < 0 {
                    String::from("none")
                } else {
                    let rights = (info >> 32) as u64;
                    let mut text = String::new();
                    if rights & centaur_abi::RIGHT_READ != 0 {
                        text.push_str("read");
                    }
                    if rights & centaur_abi::RIGHT_WRITE != 0 {
                        if !text.is_empty() {
                            text.push(',');
                        }
                        text.push_str("write");
                    }
                    if text.is_empty() {
                        String::from("none")
                    } else {
                        text
                    }
                }
            }
            None => String::from("none"),
        };
        crate::qtest!("QTEST: captest running name={name} root={caps}");
        centaurlib::exit(0);
    }
}

/// A service that always fails, used to exercise restart backoff.
#[cfg(feature = "selftest")]
pub mod crasher {
    /// Entry point.
    pub fn main() {
        crate::qtest!("QTEST: crasher running pid={}", centaurlib::sys::getpid());
        centaurlib::exit(1);
    }
}
