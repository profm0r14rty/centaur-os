//! The userland shell: a [`centaur_shell_core::Host`] over capabilities.
//!
//! Interactive mode reads the input-device capability and runs the pure line
//! editor. Script mode executes a file and supports `expect TEXT` lines, which
//! makes the utility regression script self-checking.
//!
//! External programs receive a stdin pipe when a stage feeds them and a stdout
//! pipe for capture, advertised as `CENTAUR_STDIN`/`CENTAUR_STDOUT`; their
//! stderr falls back to the shell's log sink. Structured output is decoded into
//! values directly, while raw text keeps the tab-separated fallback.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use centaur_abi::{CapTransfer, InputEvent, RIGHT_READ, RIGHT_WRITE};
use centaur_shell_core::value::{parse_size, Value};
use centaur_shell_core::{render_value, Completer, Exec, Host, LineEditor, Shell, Table};
use centaurlib::fs::{Dir, File};
use centaurlib::stream::{Mode, StreamReader, StreamWriter, MAX_VALUES};
use centaurlib::sync::SpinLock;
use centaurlib::{println, sys};

use crate::keys::KeyMapper;
use crate::util;

/// Maximum raw bytes captured from one external command.
const MAX_CAPTURE: usize = 4 * 1024 * 1024;

/// The interactive prompt, coloured with the console's ANSI SGR support.
const PROMPT: &str = "\x1b[1;36mcentaur> \x1b[0m";

/// One host-owned background job.
struct JobEntry {
    status: Arc<SpinLock<Option<i32>>>,
    foreground: Arc<SpinLock<Option<u64>>>,
}

/// The capability-backed host.
struct RealHost {
    root: u64,
    cwd: String,
    spawn_cap: u64,
    foreground: Arc<SpinLock<Option<u64>>>,
    jobs: BTreeMap<u32, JobEntry>,
    next_job: u32,
}

impl RealHost {
    fn new() -> Self {
        Self {
            root: util::root(),
            cwd: util::cwd(),
            spawn_cap: centaurlib::args::env_u64("CENTAUR_SPAWN").unwrap_or(0),
            foreground: Arc::new(SpinLock::new(None)),
            jobs: BTreeMap::new(),
            next_job: 1,
        }
    }

    fn nested(
        root: u64,
        cwd: String,
        spawn_cap: u64,
        foreground: Arc<SpinLock<Option<u64>>>,
    ) -> Self {
        Self {
            root,
            cwd,
            spawn_cap,
            foreground,
            jobs: BTreeMap::new(),
            next_job: 1,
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

    /// Parse captured text into a table when it looks structured.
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

    fn job_entry(&self, id: u32) -> Option<&JobEntry> {
        self.jobs.get(&id)
    }
}

/// Capture a child's stdout: decoded values when structured, text otherwise.
fn capture(reader: &mut StreamReader) -> centaurlib::Result<Value> {
    match reader.mode()? {
        Mode::Structured => {
            let mut values = reader.values(MAX_VALUES)?;
            Ok(match values.len() {
                0 => Value::Str(String::new()),
                1 => values.remove(0),
                _ => Value::List(values),
            })
        }
        Mode::Raw => {
            let bytes = reader.read_to_end(MAX_CAPTURE)?;
            Ok(RealHost::parse_output(&bytes))
        }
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
        input: Option<Value>,
    ) -> Result<Exec, String> {
        let program = if name.starts_with('/') {
            name.to_string()
        } else {
            alloc::format!("bin/{name}")
        };
        let output = centaurlib::pipe::create()
            .map_err(|error| alloc::format!("{name}: cannot create pipe: {error}"))?;
        let input_pipe = if input.is_some() {
            Some(
                centaurlib::pipe::create()
                    .map_err(|error| alloc::format!("{name}: cannot create stdin pipe: {error}"))?,
            )
        } else {
            None
        };
        let mut caps = alloc::vec![CapTransfer {
            handle: self.root,
            rights: RIGHT_READ | RIGHT_WRITE,
        }];
        let spawn_index = caps.len() as u64;
        if self.spawn_cap != 0 {
            caps.push(CapTransfer {
                handle: self.spawn_cap,
                rights: RIGHT_READ | centaur_abi::RIGHT_DUP,
            });
        }
        let root_value = util::decimal(0);
        let spawn_value = util::decimal(spawn_index);
        let cwd = self.cwd.clone();
        let mut env = alloc::vec![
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
        let stdio = centaurlib::proc::Stdio {
            stdin: input_pipe.as_ref().map(|pair| pair.read),
            stdout: Some(output.write),
            stderr: None,
        };
        let child = match centaurlib::proc::spawn_with_stdio(
            self.root,
            &program,
            &child_args,
            &env,
            &caps,
            self.spawn_cap,
            &program,
            stdio,
        ) {
            Ok(child) => child,
            Err(error) => {
                let _ = sys::cap_drop(output.read);
                let _ = sys::cap_drop(output.write);
                if let Some(pair) = &input_pipe {
                    let _ = sys::cap_drop(pair.read);
                    let _ = sys::cap_drop(pair.write);
                }
                return Err(alloc::format!("{name}: {error}"));
            }
        };
        let _ = sys::cap_drop(output.write);
        if let Some(pair) = &input_pipe {
            let _ = sys::cap_drop(pair.read);
        }
        if let (Some(value), Some(pair)) = (input, &input_pipe) {
            let mut writer = StreamWriter::new(pair.write);
            let result = match &value {
                Value::Str(_) | Value::Path(_) | Value::Bytes(_) => writer.write(&value.to_bytes()),
                other => writer.emit(other),
            };
            if let Err(error) = result {
                let _ = sys::cap_drop(pair.write);
                let _ = sys::cap_drop(output.read);
                let _ = child.kill();
                return Err(alloc::format!("{name}: write stdin: {error}"));
            }
        }
        if let Some(pair) = &input_pipe {
            let _ = sys::cap_drop(pair.write);
        }
        // Spawn copies the capability. Closing the parent's copy is what lets
        // the read end observe EOF when the child exits.
        *self.foreground.lock() = Some(child.handle);
        let mut reader = StreamReader::new(output.read);
        let captured = capture(&mut reader);
        let _ = sys::cap_drop(output.read);
        let status = child.wait().unwrap_or(-1);
        *self.foreground.lock() = None;
        Ok(Exec {
            value: captured.map_err(|error| alloc::format!("{name}: {error}"))?,
            status,
        })
    }

    fn write_file(&mut self, path: &str, data: &[u8], append: bool) -> Result<(), String> {
        let absolute = centaur_shell_core::normalize_path(path);
        let rel = self.relative(&absolute);
        let file = File::create(self.root, &rel).map_err(|error| error.to_string())?;
        if append {
            // `File::create` holds only WRITE, so `stat` would be denied; seek
            // to the end instead, which needs no extra right.
            let end = sys::seek(file.handle(), 0, centaur_abi::SEEK_END);
            if end < 0 {
                return Err(String::from("cannot seek to the end of the file"));
            }
        }
        file.write_all(data).map_err(|error| error.to_string())
    }

    fn canonical_dir(&mut self, path: &str) -> Option<String> {
        let absolute = centaur_shell_core::normalize_path(path);
        let rel = util::relative(&absolute);
        Dir::open(self.root, &rel).ok()?;
        Some(absolute)
    }

    fn file_kind(&mut self, path: &str) -> Option<bool> {
        let absolute = centaur_shell_core::normalize_path(path);
        let rel = util::relative(&absolute);
        if Dir::open(self.root, &rel).is_ok() {
            return Some(false);
        }
        if File::open(self.root, &rel).is_ok() {
            return Some(true);
        }
        None
    }

    fn read_file(&mut self, path: &str) -> Result<Vec<u8>, String> {
        let file = util::open(path).map_err(|error| error.to_string())?;
        file.read_to_end(util::MAX_FILE)
            .map_err(|error| error.to_string())
    }

    fn spawn_job(&mut self, line: &str) -> Result<u32, String> {
        let id = self.next_job;
        self.next_job = self.next_job.wrapping_add(1).max(1);
        let status = Arc::new(SpinLock::new(None));
        let foreground = Arc::new(SpinLock::new(None));
        let root = self.root;
        let cwd = self.cwd.clone();
        let spawn_cap = self.spawn_cap;
        let line = String::from(line);
        let thread_status = Arc::clone(&status);
        let thread_foreground = Arc::clone(&foreground);
        let job_cwd = cwd.clone();
        centaurlib::rt::spawn_thread(move |_runtime| async move {
            let mut host = RealHost::nested(root, job_cwd.clone(), spawn_cap, thread_foreground);
            let mut shell = Shell::new();
            shell.cwd = job_cwd;
            let _ = shell.execute(&line, &mut host);
            *thread_status.lock() = Some(shell.last_status);
        })
        .map_err(|error| error.to_string())?;
        self.jobs.insert(id, JobEntry { status, foreground });
        Ok(id)
    }

    fn job_state(&mut self, id: u32) -> Option<i32> {
        self.job_entry(id).and_then(|entry| *entry.status.lock())
    }

    fn wait_job(&mut self, id: u32) -> Option<i32> {
        loop {
            if let Some(status) = self.job_state(id) {
                return Some(status);
            }
            sys::sleep_ns(10_000_000);
        }
    }

    fn kill_job(&mut self, id: u32) -> Result<(), String> {
        let entry = self
            .jobs
            .get(&id)
            .ok_or_else(|| String::from("no such job"))?;
        if let Some(handle) = *entry.foreground.lock() {
            let _ = sys::kill(handle);
        }
        Ok(())
    }

    fn kill_foreground(&mut self) -> Result<(), String> {
        if let Some(handle) = *self.foreground.lock() {
            let _ = sys::kill(handle);
        }
        Ok(())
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

    fn tool_help(&mut self) -> Vec<(String, String)> {
        crate::help::TOOLS
            .iter()
            .map(|tool| (String::from(tool.name), String::from(tool.summary)))
            .collect()
    }

    fn power_off(&mut self) -> Result<(), String> {
        if let Some(signal) = centaurlib::args::env_u64("CENTAUR_SHUTDOWN_SIGNAL") {
            if sys::signal_set(signal) < 0 {
                return Err(String::from("shutdown: cannot signal PID 1"));
            }
            return Ok(());
        }
        let _ = sys::sync();
        if sys::shutdown() < 0 {
            Err(String::from("shutdown: permission denied"))
        } else {
            Ok(())
        }
    }

    fn reboot(&mut self) -> Result<(), String> {
        if let Some(signal) = centaurlib::args::env_u64("CENTAUR_REBOOT_SIGNAL") {
            if sys::signal_set(signal) < 0 {
                return Err(String::from("reboot: cannot signal PID 1"));
            }
            return Ok(());
        }
        let _ = sys::sync();
        if sys::reboot() < 0 {
            Err(String::from("reboot: permission denied"))
        } else {
            Ok(())
        }
    }

    fn report(&mut self, message: &str) {
        let line = alloc::format!("{message}\n");
        centaurlib::io::write_stderr_bytes(line.as_bytes());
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
            "hwinfo",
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
    if argv.get(1).map(String::as_str) == Some("-c") {
        let Some(line) = argv.get(2) else {
            util::fail("usage: cen -c COMMAND");
        };
        run_command_line(line);
    }
    if let Some(path) = argv.get(1) {
        // `cen script.cen` runs a script; a bare `shell` stays interactive.
        run_script(path);
    }
    interactive();
}

/// Execute one command line in a fresh shell, for `watch` and scripts.
fn run_command_line(line: &str) -> ! {
    let mut host = RealHost::new();
    let mut shell = Shell::new();
    shell.cwd = host.cwd.clone();
    match shell.execute(line, &mut host) {
        Ok(Some(value)) => {
            let rendered = render_value(&value);
            util::out(&rendered);
            if !rendered.ends_with('\n') {
                util::out("\n");
            }
        }
        Ok(None) => {}
        Err(error) => println!("{error}"),
    }
    centaurlib::exit(shell.last_status)
}

/// Execute buffered script lines and remember the last rendered value.
fn run_buffer(
    shell: &mut Shell,
    host: &mut RealHost,
    buffer: &mut String,
    last: &mut String,
    failures: &mut usize,
) {
    if buffer.trim().is_empty() {
        buffer.clear();
        return;
    }
    let text = core::mem::take(buffer);
    match shell.execute_script(&text, host) {
        Ok(Some(value)) => {
            *last = render_value(&value);
            util::out(last);
            if !last.ends_with('\n') {
                util::out("\n");
            }
        }
        Ok(None) => last.clear(),
        Err(error) => {
            *failures += 1;
            println!("ERROR: {error}");
            last.clear();
        }
    }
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
    let mut buffer = String::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(expected) = line.strip_prefix("expect ") {
            run_buffer(&mut shell, &mut host, &mut buffer, &mut last, &mut failures);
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
        buffer.push_str(raw);
        buffer.push('\n');
    }
    run_buffer(&mut shell, &mut host, &mut buffer, &mut last, &mut failures);
    let _ = checks;
    if failures == 0 {
        crate::qtest!("QTEST: utilities ok checks={checks}");
        centaurlib::exit(0);
    } else {
        crate::qtest!("QTEST: utilities FAILED checks={checks} failures={failures}");
        centaurlib::exit(1);
    }
}

/// Print the product welcome banner. The version comes from the kernel so the
/// banner cannot drift from the running image.
fn welcome() {
    let mut buffer = [0u8; 128];
    let count = sys::version(&mut buffer);
    let version = if count > 0 {
        core::str::from_utf8(&buffer[..count as usize]).unwrap_or(centaur_abi::VERSION_STRING)
    } else {
        centaur_abi::VERSION_STRING
    };
    util::out(version);
    util::out("\n");
    if let Some(build) = centaurlib::args::env("CENTAUR_BUILD_ID") {
        util::out("build ");
        util::out(build);
        util::out("\n");
    }
    util::out("type help for a list of commands\n");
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
    crate::qtest!("QTEST: shell ready pid={}", sys::getpid());
    // PID 1 has reached an interactive shell. The kernel can retire the boot
    // splash now; if no splash ran this is a no-op. The welcome banner is drawn
    // after handoff so it is visible on the framebuffer as well as serial.
    let _ = sys::splash_done();
    if centaurlib::args::env("CENTAUR_BANNER") == Some("1") {
        welcome();
    }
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
                    shell.cancel_foreground(&mut host);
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
                                let _ = rows;
                                crate::qtest!("QTEST: shell pipeline ok rows={rows}");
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
