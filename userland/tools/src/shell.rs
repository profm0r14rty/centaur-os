//! The userland shell: a [`centaur_shell_core::Host`] over capabilities.
//!
//! Interactive mode reads the input-device capability and runs the pure line
//! editor. Script mode executes a file and supports `expect TEXT` lines, which
//! makes the utility regression script self-checking.
//!
//! External programs are spawned with a private log-channel endpoint in
//! `CENTAUR_LOG`, so the shell captures their output, and with the root
//! directory in `CENTAUR_ROOT`. Structured output (tab-separated with a header)
//! is parsed back into a table, which is what lets `/bin/ls / | where ...`
//! remain typed.

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use centaur_abi::{CapTransfer, InputEvent, RIGHT_READ, RIGHT_WRITE};
use centaur_shell_core::value::{parse_size, Value};
use centaur_shell_core::{render_value, Completer, Host, LineEditor, Shell, Table};
use centaurlib::fs::{Dir, File};
use centaurlib::{println, proc, sys};

use crate::keys::KeyMapper;
use crate::util;

/// Maximum bytes captured from one external command.
const MAX_CAPTURE: usize = 256 * 1024;

/// The interactive prompt, coloured with the console's ANSI SGR support.
const PROMPT: &str = "\x1b[1;36mcentaur\x1b[0m> ";

/// The capability-backed host.
struct RealHost {
    root: u64,
    cwd: String,
    spawn_cap: u64,
}

impl RealHost {
    fn new() -> Self {
        Self {
            root: util::root(),
            cwd: util::cwd(),
            spawn_cap: centaurlib::args::env_u64("CENTAUR_SPAWN").unwrap_or(0),
        }
    }

    fn relative(&self, path: &str) -> String {
        util::relative(&centaur_shell_core::normalize_path(path))
    }

    fn list(&mut self, path: &str) -> Result<Table, String> {
        let absolute = centaur_shell_core::normalize_path(path);
        let rel = util::relative(&absolute);
        let mut dir = Dir::open(self.root, &rel).map_err(|error| error.to_string())?;
        let handle = dir.handle();
        let entries = dir.read_entries().map_err(|error| error.to_string())?;
        let mut rows = Vec::new();
        for entry in entries {
            let size = File::open_at(
                handle,
                entry.name.as_bytes(),
                centaur_abi::OPEN_READ,
                RIGHT_READ,
            )
            .and_then(|file| file.stat())
            .map(|stat| stat.size)
            .unwrap_or(0);
            rows.push(vec![
                Value::Str(entry.name),
                Value::Str(String::from(util::kind_name(entry.kind))),
                Value::Size(size),
            ]);
        }
        rows.sort_by(|left, right| left[0].display().cmp(&right[0].display()));
        Ok(Table::new(
            vec![
                String::from("name"),
                String::from("type"),
                String::from("size"),
            ],
            rows,
        ))
    }

    /// Parse captured output into a table when it looks structured.
    fn parse_output(captured: &[u8]) -> Value {
        let Ok(text) = core::str::from_utf8(captured) else {
            return Value::Bytes(captured.to_vec());
        };
        let mut lines = text.lines();
        let Some(header) = lines.next() else {
            return Value::Str(String::new());
        };
        if !header.contains('\t') {
            return Value::Str(text.trim_end().to_string());
        }
        let columns: Vec<String> = header.split('\t').map(String::from).collect();
        let mut rows = Vec::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let cells: Vec<&str> = line.split('\t').collect();
            let row = cells
                .iter()
                .enumerate()
                .map(|(index, cell)| {
                    let column = columns.get(index).map(String::as_str).unwrap_or("");
                    if column == "size" {
                        match parse_size(cell) {
                            Some(size) => Value::Size(size),
                            None => Value::Str(String::from(*cell)),
                        }
                    } else {
                        Value::Str(String::from(*cell))
                    }
                })
                .collect();
            rows.push(row);
        }
        Value::Table(Table::new(columns, rows))
    }
}

impl Host for RealHost {
    fn list_dir(&mut self, path: &str) -> Result<Table, String> {
        self.list(path)
    }

    fn run_external(
        &mut self,
        name: &str,
        args: &[String],
        _input: Option<Value>,
    ) -> Result<Value, String> {
        let program = if name.starts_with('/') {
            name.to_string()
        } else {
            alloc::format!("bin/{name}")
        };
        let mut endpoints = [0u64; 2];
        if sys::channel_create(&mut endpoints) < 0 {
            return Err(String::from("cannot create capture channel"));
        }
        let (child_end, parent_end) = (endpoints[0], endpoints[1]);
        let mut caps = alloc::vec![
            CapTransfer {
                handle: child_end,
                rights: RIGHT_READ | RIGHT_WRITE,
            },
            CapTransfer {
                handle: self.root,
                rights: RIGHT_READ | RIGHT_WRITE,
            },
        ];
        let spawn_index = caps.len() as u64;
        if self.spawn_cap != 0 {
            caps.push(CapTransfer {
                handle: self.spawn_cap,
                rights: RIGHT_READ | centaur_abi::RIGHT_DUP,
            });
        }
        let log_value = util::decimal(0);
        let root_value = util::decimal(1);
        let spawn_value = util::decimal(spawn_index);
        let cwd = self.cwd.clone();
        let mut env = alloc::vec![
            ("CENTAUR_LOG", log_value.as_str()),
            ("CENTAUR_ROOT", root_value.as_str()),
            ("CENTAUR_PIPE", "1"),
            ("CENTAUR_STRUCTURED", "1"),
            ("CENTAUR_CWD", cwd.as_str()),
        ];
        if self.spawn_cap != 0 {
            env.push(("CENTAUR_SPAWN", spawn_value.as_str()));
        }
        let mut child_args: Vec<&str> = vec![name];
        child_args.extend(args.iter().map(String::as_str));
        let child = match centaurlib::proc::spawn_with_cap(
            self.root,
            &program,
            &child_args,
            &env,
            &caps,
            self.spawn_cap,
            &program,
        ) {
            Ok(child) => child,
            Err(error) => {
                let _ = sys::cap_drop(child_end);
                let _ = sys::cap_drop(parent_end);
                return Err(alloc::format!("{name}: {error}"));
            }
        };
        // The child owns a duplicate of `child_end`; closing ours makes the
        // capture channel report end-of-stream when the child exits.
        let _ = sys::cap_drop(child_end);
        let mut captured = Vec::new();
        let mut buffer = [0u8; 2048];
        let mut handles = [0u64; 8];
        loop {
            let count = sys::channel_recv(
                parent_end,
                &mut buffer,
                &mut handles,
                centaur_abi::CHANNEL_NONBLOCK,
            );
            if count > 0 {
                if captured.len() + count as usize > MAX_CAPTURE {
                    break;
                }
                captured.extend_from_slice(&buffer[..count as usize]);
                continue;
            }
            if proc::is_zombie(child.pid) {
                // The child's handles (and its channel end) are released when
                // `wait` reaps it, so drain what is already queued first.
                loop {
                    let count = sys::channel_recv(
                        parent_end,
                        &mut buffer,
                        &mut handles,
                        centaur_abi::CHANNEL_NONBLOCK,
                    );
                    if count <= 0 {
                        break;
                    }
                    captured.extend_from_slice(&buffer[..count as usize]);
                }
                break;
            }
            if count != -11 && count != 0 {
                break;
            }
            sys::sleep_ns(1_000_000);
        }
        let _ = sys::cap_drop(parent_end);
        let status = child.wait().unwrap_or(-1);
        if status != 0 {
            return Err(alloc::format!("{name}: exited with status {status}"));
        }
        Ok(RealHost::parse_output(&captured))
    }

    fn write_file(&mut self, path: &str, data: &[u8], append: bool) -> Result<(), String> {
        let absolute = centaur_shell_core::normalize_path(path);
        let rel = self.relative(&absolute);
        let file = File::create(self.root, &rel).map_err(|error| error.to_string())?;
        if append {
            let size = file.size().unwrap_or(0);
            let _ = sys::seek(file.handle(), size as i64, centaur_abi::SEEK_SET);
        }
        file.write_all(data).map_err(|error| error.to_string())
    }

    fn canonical_dir(&mut self, path: &str) -> Option<String> {
        let absolute = centaur_shell_core::normalize_path(path);
        let rel = util::relative(&absolute);
        Dir::open(self.root, &rel).ok()?;
        Some(absolute)
    }

    fn spawn_background(&mut self, line: &str) -> Result<(), String> {
        let line = line.to_string();
        let root = self.root;
        let cwd = self.cwd.clone();
        let spawn_cap = self.spawn_cap;
        let spawn = centaurlib::rt::spawn_thread(move |_runtime| async move {
            let mut host = RealHost {
                root,
                cwd: cwd.clone(),
                spawn_cap,
            };
            let mut shell = Shell::new();
            shell.cwd = cwd;
            let _ = shell.execute(&line, &mut host);
        });
        spawn.map(|_| ()).map_err(|error| error.to_string())
    }

    fn glob(&mut self, pattern: &str) -> Vec<String> {
        let absolute = centaur_shell_core::normalize_path(pattern);
        let (directory, mask) = match absolute.rsplit_once('/') {
            Some((directory, mask)) => (directory, mask),
            None => ("/", absolute.as_str()),
        };
        let directory = if directory.is_empty() { "/" } else { directory };
        let mut matches = Vec::new();
        if let Ok(mut dir) = Dir::open(self.root, &util::relative(directory)) {
            if let Ok(entries) = dir.read_entries() {
                for entry in entries {
                    if wildcard(mask, &entry.name) {
                        let prefix = pattern.rsplit_once('/').map(|(prefix, _)| prefix);
                        let value = match prefix {
                            Some(prefix) => alloc::format!("{prefix}/{}", entry.name),
                            None => entry.name,
                        };
                        matches.push(value);
                    }
                }
            }
        }
        matches
    }

    fn environment(&mut self) -> Vec<(String, String)> {
        centaurlib::args::env_all()
    }
}

/// Simple `*`/`?` glob matching.
fn wildcard(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut pattern_index = 0;
    let mut text_index = 0;
    let mut star: Option<usize> = None;
    let mut star_text = 0;
    while text_index < text.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == '?' || pattern[pattern_index] == text[text_index])
        {
            pattern_index += 1;
            text_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == '*' {
            star = Some(pattern_index);
            pattern_index += 1;
            star_text = text_index;
        } else if let Some(star_index) = star {
            pattern_index = star_index + 1;
            star_text += 1;
            text_index = star_text;
        } else {
            return false;
        }
    }
    while pattern_index < pattern.len() && pattern[pattern_index] == '*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

/// Tab completion for command names and paths.
struct ShellCompleter {
    root: u64,
    cwd: String,
}

impl Completer for ShellCompleter {
    fn complete(&mut self, prefix: &str) -> Vec<String> {
        const COMMANDS: &[&str] = &[
            "cd",
            "ls",
            "where",
            "select",
            "sort-by",
            "get",
            "each",
            "first",
            "last",
            "length",
            "echo",
            "help",
            "history",
            "env",
            "variables",
            "jobs",
            "fg",
            "exit",
            "cat",
            "mkdir",
            "rm",
            "cp",
            "mv",
            "stat",
            "ps",
            "free",
            "uptime",
            "uname",
            "date",
            "clear",
            "hexdump",
            "snapshot",
            "shutdown",
            "reboot",
            "ed",
            "centaurfetch",
        ];
        let mut candidates = Vec::new();
        if prefix.contains('/') {
            let (directory, name) = match prefix.rsplit_once('/') {
                Some((directory, name)) => (directory, name),
                None => ("/", prefix),
            };
            let directory = if directory.is_empty() { "/" } else { directory };
            if let Ok(mut dir) = Dir::open(self.root, &util::relative(directory)) {
                if let Ok(entries) = dir.read_entries() {
                    for entry in entries {
                        if entry.name.starts_with(name) {
                            candidates.push(alloc::format!("{directory}/{}", entry.name));
                        }
                    }
                }
            }
            return candidates;
        }
        for command in COMMANDS {
            if command.starts_with(prefix) {
                candidates.push(String::from(*command));
            }
        }
        if let Ok(mut dir) = Dir::open(self.root, &util::relative(&self.cwd)) {
            if let Ok(entries) = dir.read_entries() {
                for entry in entries {
                    if entry.name.starts_with(prefix) {
                        candidates.push(entry.name);
                    }
                }
            }
        }
        candidates
    }
}

/// Entry point for the `shell` binary.
pub fn main() {
    let argv = util::args();
    if argv.get(1).map(String::as_str) == Some("--script") {
        let Some(path) = argv.get(2) else {
            util::fail("usage: shell --script FILE");
        };
        run_script(path);
    }
    interactive();
}

/// Execute a script, honouring `expect TEXT` assertions.
fn run_script(path: &str) -> ! {
    let text = match util::open(path) {
        Ok(file) => match file.read_to_end(util::MAX_FILE) {
            Ok(data) => match String::from_utf8(data) {
                Ok(text) => text,
                Err(_) => util::fail("script is not UTF-8"),
            },
            Err(error) => util::fail(&alloc::format!("{path}: {error}")),
        },
        Err(error) => util::fail(&alloc::format!("{path}: {error}")),
    };
    let mut host = RealHost::new();
    let mut shell = Shell::new();
    shell.cwd = host.cwd.clone();
    let mut checks = 0usize;
    let mut failures = 0usize;
    let mut last = String::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(expected) = line.strip_prefix("expect ") {
            checks += 1;
            if last.contains(expected) {
                println!("CHECK ok: {expected}");
            } else {
                failures += 1;
                println!(
                    "CHECK FAILED line {}: expected `{}` in:\n{}",
                    index + 1,
                    expected,
                    last
                );
            }
            continue;
        }
        match shell.execute(line, &mut host) {
            Ok(Some(value)) => {
                last = render_value(&value);
                util::out(&last);
                if !last.ends_with('\n') {
                    util::out("\n");
                }
            }
            Ok(None) => last.clear(),
            Err(error) => {
                failures += 1;
                println!("ERROR line {}: {line}: {error}", index + 1);
                last.clear();
            }
        }
    }
    if failures == 0 {
        println!("QTEST: utilities ok checks={checks}");
        centaurlib::exit(0);
    } else {
        println!("QTEST: utilities FAILED checks={checks} failures={failures}");
        centaurlib::exit(1);
    }
}

/// Read keys from the input capability and execute lines.
fn interactive() -> ! {
    let Some(input) = centaurlib::args::env_u64("CENTAUR_INPUT") else {
        util::fail("shell: no input capability (set CENTAUR_INPUT)");
    };
    let done = centaurlib::args::env_u64("CENTAUR_DONE");
    let mut host = RealHost::new();
    let mut shell = Shell::new();
    shell.cwd = host.cwd.clone();
    let mut editor = LineEditor::new();
    let mut mapper = KeyMapper::new();
    let mut completer = ShellCompleter {
        root: host.root,
        cwd: host.cwd.clone(),
    };
    println!("QTEST: shell ready pid={}", sys::getpid());
    util::out(&editor.render(PROMPT));
    let mut finished = false;
    while !finished {
        let mut events = [InputEvent::default(); 32];
        let count = sys::input_read(input, &mut events);
        if count <= 0 {
            sys::sleep_ns(20_000_000);
            continue;
        }
        for event in &events[..count as usize] {
            let Some(key) = mapper.translate(event) else {
                continue;
            };
            match editor.handle(key, &mut completer) {
                centaur_shell_core::Action::Pending => {}
                centaur_shell_core::Action::Completion => {
                    util::out(&editor.render(PROMPT));
                }
                centaur_shell_core::Action::Cancel => {
                    util::out("\n");
                    util::out(PROMPT);
                }
                centaur_shell_core::Action::Exit => {
                    finished = true;
                }
                centaur_shell_core::Action::Submit(line) => {
                    util::out("\n");
                    match shell.execute(&line, &mut host) {
                        Ok(Some(value)) => {
                            let rendered = render_value(&value);
                            util::out(&rendered);
                            util::out("\n");
                            if line.trim() == "ls | where size > 1kb | sort-by name" {
                                let rows = match &value {
                                    Value::Table(table) => table.rows.len(),
                                    _ => 0,
                                };
                                println!("QTEST: shell pipeline ok rows={rows}");
                                if let Some(signal) = done {
                                    let _ = sys::signal_set(signal);
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(error) => println!("error: {error}"),
                    }
                    if shell.should_exit {
                        finished = true;
                    } else {
                        util::out(&editor.render(PROMPT));
                    }
                }
            }
        }
    }
    if let Some(signal) = done {
        let _ = sys::signal_set(signal);
    }
    let _ = sys::cap_drop(input);
    centaurlib::exit(0);
}

#[cfg(test)]
mod tests {
    use super::wildcard;

    #[test]
    fn glob_matching() {
        assert!(wildcard("*.dat", "big.dat"));
        assert!(wildcard("*", "anything"));
        assert!(wildcard("a?c", "abc"));
        assert!(!wildcard("*.dat", "big.txt"));
    }
}
