//! Small utilities: less, env, sleep, kill, and watch.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use centaur_shell_core::value::{parse_duration, Value};
use centaurlib::proc;
use centaurlib::{args, sys};

use crate::keys::KeyMapper;
use crate::util;

/// `env`: print the process environment.
pub fn env() {
    util::maybe_help("env");
    let values = args::env_all();
    if util::structured() {
        let rows = values
            .into_iter()
            .map(|(name, value)| alloc::vec![Value::Str(name), Value::Str(value)])
            .collect();
        util::emit_rows(&["name", "value"], rows);
        return;
    }
    for (name, value) in values {
        util::out(&format!("{name}={value}\n"));
    }
}

/// `sleep DURATION`: seconds, or a value such as `250ms` / `2s`.
pub fn sleep() {
    util::maybe_help("sleep");
    let argv = util::args();
    let Some(value) = argv.get(1) else {
        util::fail("usage: sleep DURATION");
    };
    let nanos = if let Some(nanos) = parse_duration(value) {
        nanos
    } else {
        match value.parse::<f64>() {
            Ok(seconds) if seconds >= 0.0 => (seconds * 1_000_000_000.0) as u64,
            _ => util::fail(&format!("sleep: bad duration `{value}`")),
        }
    };
    sys::sleep_ns(nanos);
}

/// `kill --handle N`: terminate a process capability.
///
/// Job control (`kill %1`) is a shell builtin because only the shell owns those
/// process handles; a standalone process cannot resolve a pid to a capability
/// without ambient authority.
pub fn kill() {
    util::maybe_help("kill");
    let argv = util::args();
    let mut handle = None;
    let mut index = 1;
    while index < argv.len() {
        match argv[index].as_str() {
            "-9" | "-TERM" | "-KILL" => {}
            "--handle" => {
                index += 1;
                handle = argv.get(index).and_then(|value| value.parse::<u64>().ok());
            }
            _ => {}
        }
        index += 1;
    }
    let Some(handle) = handle else {
        util::fail("kill: use `kill --handle N` (job control is a shell builtin)");
    };
    if sys::kill(handle) < 0 {
        util::fail("kill: invalid handle");
    }
}

/// `less [--cat]`: print stdin, paging when an input device is available.
pub fn less() {
    util::maybe_help("less");
    let argv = util::args();
    let force_plain = argv.iter().any(|argument| argument == "--cat");
    let text = util::stdin_text();
    let input = args::env_u64("CENTAUR_INPUT");
    if force_plain || input.is_none() {
        util::out(&text);
        return;
    }
    let lines: Vec<&str> = text.lines().collect();
    let Some(input) = input else {
        util::out(&text);
        return;
    };
    let mut mapper = KeyMapper::new();
    let mut index = 0usize;
    while index < lines.len() {
        let end = (index + 20).min(lines.len());
        for line in &lines[index..end] {
            util::out(line);
            util::out("\n");
        }
        util::out("-- more -- (space: next, q: quit)");
        index = end;
        loop {
            let mut events = [centaur_abi::InputEvent::default(); 8];
            let count = sys::input_read(input, &mut events);
            if count <= 0 {
                sys::sleep_ns(20_000_000);
                continue;
            }
            let mut done = false;
            let mut quit = false;
            for event in &events[..count as usize] {
                match mapper.translate(event) {
                    Some(centaur_shell_core::Key::Char('q'))
                    | Some(centaur_shell_core::Key::CtrlC)
                    | Some(centaur_shell_core::Key::CtrlD) => {
                        quit = true;
                        done = true;
                    }
                    Some(centaur_shell_core::Key::Enter)
                    | Some(centaur_shell_core::Key::Char(' ')) => {
                        done = true;
                    }
                    _ => {}
                }
            }
            if done {
                util::out("\x1b[K");
                if quit {
                    return;
                }
                break;
            }
        }
    }
}

/// `watch [-n SECONDS] [-c COUNT] COMMAND...`.
pub fn watch() {
    util::maybe_help("watch");
    let argv = util::args();
    let mut interval = 2u64;
    let mut count = u64::MAX;
    let mut command = String::new();
    let mut index = 1;
    while index < argv.len() {
        match argv[index].as_str() {
            "-n" | "--interval" => {
                index += 1;
                interval = argv
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(2);
            }
            "-c" | "--count" => {
                index += 1;
                count = argv
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(u64::MAX);
            }
            other => {
                if !command.is_empty() {
                    command.push(' ');
                }
                command.push_str(other);
            }
        }
        index += 1;
    }
    if command.is_empty() {
        util::fail("usage: watch [-n SECONDS] [-c COUNT] COMMAND...");
    }
    let root = util::root();
    let spawn_cap = args::env_u64("CENTAUR_SPAWN").unwrap_or(0);
    let mut iteration = 0u64;
    while iteration < count {
        if !util::structured() {
            util::out("\x1b[2J\x1b[H");
        }
        util::out(&format!(
            "Every {interval}s: {command}    (uptime {}ms)\n\n",
            sys::uptime_ns() / 1_000_000
        ));
        let mut caps = alloc::vec![centaur_abi::CapTransfer {
            handle: root,
            rights: centaur_abi::RIGHT_READ | centaur_abi::RIGHT_WRITE,
        }];
        let spawn_value = if spawn_cap != 0 {
            caps.push(centaur_abi::CapTransfer {
                handle: spawn_cap,
                rights: centaur_abi::RIGHT_READ | centaur_abi::RIGHT_DUP,
            });
            "1"
        } else {
            "0"
        };
        let env = [("CENTAUR_ROOT", "0"), ("CENTAUR_SPAWN", spawn_value)];
        match proc::spawn_with_cap(
            root,
            "bin/cen",
            &["cen", "-c", &command],
            &env,
            &caps,
            spawn_cap,
            "bin/cen",
        ) {
            Ok(child) => {
                let _ = child.wait();
            }
            Err(error) => {
                util::out(&format!("watch: {error}\n"));
            }
        }
        iteration += 1;
        if iteration < count {
            sys::sleep_ns(interval.saturating_mul(1_000_000_000));
        }
    }
}
