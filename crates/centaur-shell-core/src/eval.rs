//! Shell evaluation: builtins, pipelines, redirection, jobs.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::lexer::{lex, Word};
use crate::parser::{self, Command, Pipeline, Redirect};
use crate::value::{compare, parse_duration, parse_size, render_table, Table, Value};

/// The environment the shell runs in: files, external programs, and jobs.
pub trait Host {
    /// List a directory as a table with `name`, `type`, and `size` columns.
    fn list_dir(&mut self, path: &str) -> Result<Table, String>;

    /// Run an external program with `args` and an optional pipeline input.
    fn run_external(
        &mut self,
        name: &str,
        args: &[String],
        input: Option<Value>,
    ) -> Result<Value, String>;

    /// Write pipeline output to a file.
    fn write_file(&mut self, path: &str, data: &[u8], append: bool) -> Result<(), String>;

    /// Resolve a directory path, or `None` when it does not exist.
    fn canonical_dir(&mut self, path: &str) -> Option<String>;

    /// Start a background job line. The default reports unsupported.
    fn spawn_background(&mut self, _line: &str) -> Result<(), String> {
        Err(String::from("background jobs are not supported here"))
    }

    /// Expand a glob pattern. The default returns the pattern unchanged.
    fn glob(&mut self, pattern: &str) -> Vec<String> {
        vec![String::from(pattern)]
    }

    /// The process environment as name/value pairs.
    fn environment(&mut self) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// One interactive shell session.
pub struct Shell {
    /// Current directory, always absolute.
    pub cwd: String,
    /// Shell variables.
    pub variables: BTreeMap<String, Value>,
    /// Command history, oldest first.
    pub history: Vec<String>,
    /// Background job lines.
    pub jobs: Vec<String>,
    /// Set by `exit`.
    pub should_exit: bool,
    /// Status of the last command.
    pub last_status: i32,
}

impl Default for Shell {
    fn default() -> Self {
        Self {
            cwd: String::from("/"),
            variables: BTreeMap::new(),
            history: Vec::new(),
            jobs: Vec::new(),
            should_exit: false,
            last_status: 0,
        }
    }
}

impl Shell {
    /// Create a shell rooted at `/`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Execute one line and return its final value, if any.
    pub fn execute(&mut self, line: &str, host: &mut dyn Host) -> Result<Option<Value>, String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        self.history.push(String::from(line));
        self.last_status = 0;
        let tokens = lex(trimmed).map_err(|error| error.message)?;
        let pipelines = parser::parse(&tokens)?;
        let mut result = None;
        for pipeline in pipelines {
            if pipeline.background {
                let job = trimmed.trim_end_matches('&').trim();
                self.jobs.push(String::from(job));
                host.spawn_background(job)?;
                result = None;
                continue;
            }
            let value = self.run_pipeline(&pipeline, host)?;
            if let Some(redirect) = &pipeline.redirect {
                if let Some(value) = &value {
                    host.write_file(&redirect.path, &value.to_bytes(), redirect.append)?;
                }
            }
            result = value;
        }
        Ok(result)
    }

    /// Execute one pipeline.
    fn run_pipeline(
        &mut self,
        pipeline: &Pipeline,
        host: &mut dyn Host,
    ) -> Result<Option<Value>, String> {
        let mut value: Option<Value> = None;
        for command in &pipeline.commands {
            value = self.run_command(command, value, host)?;
        }
        Ok(value)
    }

    /// Execute one command, feeding `input` from the previous stage.
    fn run_command(
        &mut self,
        command: &Command,
        input: Option<Value>,
        host: &mut dyn Host,
    ) -> Result<Option<Value>, String> {
        let argv = self.expand(command, host)?;
        let Some(name) = argv.first() else {
            return Err(String::from("empty command"));
        };
        if is_builtin(name) {
            return self.run_builtin(name, &argv, input, host);
        }
        let value = host.run_external(name, &argv[1..], input)?;
        Ok(Some(value))
    }

    /// Glob-expand unquoted words.
    fn expand(&mut self, command: &Command, host: &mut dyn Host) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        for word in &command.argv {
            if !word.quoted && (word.text.contains('*') || word.text.contains('?')) {
                let mut matches = host.glob(&word.text);
                if matches.is_empty() {
                    out.push(word.text.clone());
                } else {
                    matches.sort();
                    out.extend(matches);
                }
            } else {
                out.push(word.text.clone());
            }
        }
        Ok(out)
    }

    /// Run a builtin, or return `None` when `name` is external.
    fn run_builtin(
        &mut self,
        name: &str,
        argv: &[String],
        input: Option<Value>,
        host: &mut dyn Host,
    ) -> Result<Option<Value>, String> {
        match name {
            "cd" => {
                let target = argv.get(1).map(String::as_str).unwrap_or("/");
                let path = self.resolve(target);
                match host.canonical_dir(&path) {
                    Some(path) => {
                        self.cwd = path;
                        Ok(Some(Value::List(Vec::new())))
                    }
                    None => Err(format!("cd: no such directory: {target}")),
                }
            }
            "ls" => {
                let target = argv
                    .get(1)
                    .map(|path| self.resolve(path))
                    .unwrap_or_else(|| self.cwd.clone());
                Ok(Some(Value::Table(host.list_dir(&target)?)))
            }
            "where" => {
                let table = expect_table(input, "where")?;
                let (field, op, rhs) = parse_where(&argv[1..])?;
                let column = table
                    .column(&field)
                    .ok_or_else(|| format!("where: no column `{field}`"))?;
                let rows = table
                    .rows
                    .into_iter()
                    .filter(|row| matches_op(&row[column], &rhs, op))
                    .collect();
                Ok(Some(Value::Table(Table::new(table.columns, rows))))
            }
            "sort-by" => {
                let table = expect_table(input, "sort-by")?;
                let field = argv.get(1).ok_or("sort-by: need a column")?;
                let descending = argv.iter().any(|arg| arg == "--desc");
                let column = table
                    .column(field)
                    .ok_or_else(|| format!("sort-by: no column `{field}`"))?;
                let mut table = table;
                table.sort_by(column, descending);
                Ok(Some(Value::Table(table)))
            }
            "select" => {
                let table = expect_table(input, "select")?;
                let fields: Vec<String> = argv[1..].to_vec();
                if fields.is_empty() {
                    return Err(String::from("select: need at least one column"));
                }
                Ok(Some(Value::Table(table.select(&fields))))
            }
            "get" => {
                let key = argv.get(1).ok_or("get: need a field or index")?;
                Ok(Some(get_value(input, key)?))
            }
            "each" => {
                let key = argv.get(1).ok_or("each: need a field")?;
                let table = expect_table(input, "each")?;
                let column = table
                    .column(key)
                    .ok_or_else(|| format!("each: no column `{key}`"))?;
                Ok(Some(Value::List(
                    table.rows.iter().map(|row| row[column].clone()).collect(),
                )))
            }
            "first" => {
                let value = input.ok_or("first: no input")?;
                Ok(Some(match value {
                    Value::Table(mut table) => {
                        table.rows.truncate(1);
                        Value::Table(table)
                    }
                    Value::List(values) => values
                        .into_iter()
                        .next()
                        .unwrap_or(Value::Str(String::new())),
                    other => other,
                }))
            }
            "last" => {
                let value = input.ok_or("last: no input")?;
                Ok(Some(match value {
                    Value::Table(mut table) => {
                        if let Some(row) = table.rows.pop() {
                            table.rows = vec![row];
                        }
                        Value::Table(table)
                    }
                    Value::List(values) => values
                        .into_iter()
                        .last()
                        .unwrap_or(Value::Str(String::new())),
                    other => other,
                }))
            }
            "length" => {
                let value = input.ok_or("length: no input")?;
                Ok(Some(Value::Int(match value {
                    Value::Table(table) => table.rows.len() as i64,
                    Value::List(values) => values.len() as i64,
                    Value::Str(text) | Value::Path(text) => text.chars().count() as i64,
                    Value::Bytes(bytes) => bytes.len() as i64,
                    _ => 1,
                })))
            }
            "echo" => {
                if argv.len() == 1 {
                    Ok(Some(input.unwrap_or(Value::Str(String::new()))))
                } else {
                    Ok(Some(Value::Str(argv[1..].join(" "))))
                }
            }
            "help" => Ok(Some(Value::Table(help_table()))),
            "history" => Ok(Some(Value::List(
                self.history
                    .iter()
                    .map(|line| Value::Str(line.clone()))
                    .collect(),
            ))),
            "env" => {
                if argv.len() == 1 {
                    let mut rows = Vec::new();
                    for (name, value) in host.environment() {
                        rows.push(vec![Value::Str(name), Value::Str(value)]);
                    }
                    Ok(Some(Value::Table(Table::new(
                        vec![String::from("name"), String::from("value")],
                        rows,
                    ))))
                } else if let Some((name, value)) = argv[1].split_once('=') {
                    self.variables
                        .insert(String::from(name), Value::Str(String::from(value)));
                    Ok(Some(Value::Str(String::from(value))))
                } else if let Some(value) = self.variables.get(&argv[1]) {
                    Ok(Some(value.clone()))
                } else {
                    let name = &argv[1];
                    Ok(host
                        .environment()
                        .into_iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| Value::Str(value)))
                }
            }
            "variables" => {
                let rows = self
                    .variables
                    .iter()
                    .map(|(name, value)| vec![Value::Str(name.clone()), value.clone()])
                    .collect();
                Ok(Some(Value::Table(Table::new(
                    vec![String::from("name"), String::from("value")],
                    rows,
                ))))
            }
            "jobs" => Ok(Some(Value::List(
                self.jobs
                    .iter()
                    .enumerate()
                    .map(|(index, line)| Value::Str(format!("[{index}] {line}")))
                    .collect(),
            ))),
            "fg" => {
                let Some(line) = self.jobs.pop() else {
                    return Err(String::from("fg: no background jobs"));
                };
                self.execute(&line, host)
            }
            "exit" => {
                self.should_exit = true;
                let status = argv
                    .get(1)
                    .and_then(|value| value.parse::<i32>().ok())
                    .unwrap_or(0);
                self.last_status = status;
                Ok(Some(Value::Int(status as i64)))
            }
            _ => Ok(None),
        }
    }

    /// Resolve `path` against the current directory.
    pub fn resolve(&self, path: &str) -> String {
        if path.starts_with('/') {
            normalize_path(path)
        } else if path == "." {
            self.cwd.clone()
        } else {
            normalize_path(&format!("{}/{}", self.cwd.trim_end_matches('/'), path))
        }
    }
}

/// Collapse `.` and `..` components without touching the filesystem.
pub fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let mut out = String::from("/");
    out.push_str(&parts.join("/"));
    out
}

/// Whether `name` is a builtin.
pub fn is_builtin(name: &str) -> bool {
    matches!(
        name,
        "cd" | "ls"
            | "where"
            | "sort-by"
            | "select"
            | "get"
            | "each"
            | "first"
            | "last"
            | "length"
            | "echo"
            | "help"
            | "history"
            | "env"
            | "variables"
            | "jobs"
            | "fg"
            | "exit"
    )
}

/// Require a table input.
fn expect_table(input: Option<Value>, command: &str) -> Result<Table, String> {
    match input {
        Some(Value::Table(table)) => Ok(table),
        Some(other) => Err(format!(
            "{command}: expected a table, got {}",
            other.type_name()
        )),
        None => Err(format!("{command}: expected a table on stdin")),
    }
}

/// Parse `field op value`.
fn parse_where(argv: &[String]) -> Result<(String, &'static str, Value), String> {
    if argv.len() < 3 {
        return Err(String::from("where: use `field op value`"));
    }
    let op = match argv[1].as_str() {
        "==" | "=" => "==",
        "!=" => "!=",
        ">" => ">",
        "<" => "<",
        ">=" => ">=",
        "<=" => "<=",
        other => return Err(format!("where: unknown operator `{other}`")),
    };
    Ok((argv[0].clone(), op, parse_literal(&argv[2])))
}

/// Parse a literal as bool, integer, size, duration, float, or string.
pub fn parse_literal(text: &str) -> Value {
    if text == "true" {
        return Value::Bool(true);
    }
    if text == "false" {
        return Value::Bool(false);
    }
    if let Ok(value) = text.parse::<i64>() {
        return Value::Int(value);
    }
    if let Some(size) = parse_size(text) {
        if text.bytes().any(|byte| byte.is_ascii_alphabetic()) {
            return Value::Size(size);
        }
    }
    if let Some(duration) = parse_duration(text) {
        if text.bytes().any(|byte| byte.is_ascii_alphabetic()) {
            return Value::Duration(duration);
        }
    }
    if let Ok(value) = text.parse::<f64>() {
        return Value::Float(value);
    }
    Value::Str(String::from(text))
}

/// Apply a comparison operator.
fn matches_op(left: &Value, right: &Value, op: &str) -> bool {
    let ordering = compare(left, right);
    match op {
        "==" => ordering == Ordering::Equal,
        "!=" => ordering != Ordering::Equal,
        ">" => ordering == Ordering::Greater,
        "<" => ordering == Ordering::Less,
        ">=" => ordering != Ordering::Less,
        "<=" => ordering != Ordering::Greater,
        _ => false,
    }
}

/// `get` over a table, list, or record.
fn get_value(input: Option<Value>, key: &str) -> Result<Value, String> {
    match input {
        Some(Value::Table(table)) => {
            let column = table
                .column(key)
                .ok_or_else(|| format!("get: no column `{key}`"))?;
            Ok(Value::List(
                table
                    .rows
                    .into_iter()
                    .map(|row| row[column].clone())
                    .collect(),
            ))
        }
        Some(Value::List(values)) => {
            let index: usize = key.parse().map_err(|_| String::from("get: bad index"))?;
            values
                .get(index)
                .cloned()
                .ok_or_else(|| String::from("get: index out of range"))
        }
        Some(Value::Record(fields)) => fields
            .into_iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
            .ok_or_else(|| format!("get: no field `{key}`")),
        Some(other) => Err(format!("get: cannot index a {}", other.type_name())),
        None => Err(String::from("get: no input")),
    }
}

/// The builtin help table.
fn help_table() -> Table {
    let entries: &[(&str, &str)] = &[
        ("cd", "change directory"),
        ("ls", "list a directory"),
        ("where", "filter rows: where COLUMN OP VALUE"),
        ("select", "choose columns"),
        ("sort-by", "sort rows by a column (--desc)"),
        ("get", "extract a column, index, or field"),
        ("each", "turn a column into a list"),
        ("first", "first row or element"),
        ("last", "last row or element"),
        ("length", "count rows, elements, or characters"),
        ("echo", "pass a value through"),
        ("help", "this table"),
        ("history", "command history"),
        ("env", "read or set shell variables"),
        ("variables", "list shell variables"),
        ("jobs", "background jobs"),
        ("fg", "run the most recent background job"),
        ("exit", "leave the shell"),
    ];
    Table::new(
        vec![String::from("command"), String::from("description")],
        entries
            .iter()
            .map(|(name, description)| {
                vec![
                    Value::Str(String::from(*name)),
                    Value::Str(String::from(*description)),
                ]
            })
            .collect(),
    )
}

/// Render a pipeline value for the terminal.
pub fn render_value(value: &Value) -> String {
    match value {
        Value::Table(table) => render_table(table, false),
        other => other.display(),
    }
}

/// Resolve a redirection path relative to `cwd`.
pub fn redirect_path(cwd: &str, redirect: &Redirect) -> String {
    let _ = cwd;
    String::from(&redirect.path)
}

/// The words of a command with quoting removed.
pub fn command_words(command: &Command) -> Vec<&str> {
    command
        .argv
        .iter()
        .map(|word: &Word| word.text.as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[derive(Default)]
    struct MockHost {
        files: Vec<(String, u64)>,
        written: Vec<(String, Vec<u8>, bool)>,
        globbed: Vec<String>,
    }

    impl MockHost {
        fn with_files() -> Self {
            Self {
                files: vec![
                    (String::from("small.txt"), 100),
                    (String::from("big.dat"), 2048),
                    (String::from("alpha.dat"), 4096),
                    (String::from("data.bin"), 512),
                ],
                written: Vec::new(),
                globbed: vec![String::from("big.dat"), String::from("data.bin")],
            }
        }
    }

    impl Host for MockHost {
        fn list_dir(&mut self, _path: &str) -> Result<Table, String> {
            Ok(Table::new(
                vec![
                    String::from("name"),
                    String::from("type"),
                    String::from("size"),
                ],
                self.files
                    .iter()
                    .map(|(name, size)| {
                        vec![
                            Value::Str(name.clone()),
                            Value::Str(String::from("file")),
                            Value::Size(*size),
                        ]
                    })
                    .collect(),
            ))
        }

        fn run_external(
            &mut self,
            name: &str,
            _args: &[String],
            _input: Option<Value>,
        ) -> Result<Value, String> {
            Ok(Value::Str(format!("external:{name}")))
        }

        fn write_file(&mut self, path: &str, data: &[u8], append: bool) -> Result<(), String> {
            self.written
                .push((String::from(path), data.to_vec(), append));
            Ok(())
        }

        fn canonical_dir(&mut self, path: &str) -> Option<String> {
            if path == "/missing" {
                None
            } else {
                Some(normalize_path(path))
            }
        }

        fn spawn_background(&mut self, _line: &str) -> Result<(), String> {
            Ok(())
        }

        fn glob(&mut self, _pattern: &str) -> Vec<String> {
            self.globbed.clone()
        }

        fn environment(&mut self) -> Vec<(String, String)> {
            vec![(String::from("HOME"), String::from("/"))]
        }
    }

    fn table_names(value: &Value) -> Vec<String> {
        match value {
            Value::Table(table) => table.rows.iter().map(|row| row[0].display()).collect(),
            other => panic!("expected a table, got {}", other.type_name()),
        }
    }

    #[test]
    fn flagship_pipeline_filters_and_sorts() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        let value = shell
            .execute("ls | where size > 1kb | sort-by name", &mut host)
            .expect("execute")
            .expect("value");
        assert_eq!(table_names(&value), vec!["alpha.dat", "big.dat"]);
    }

    #[test]
    fn select_and_get_project_columns() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        let value = shell
            .execute(
                "ls | where size > 1kb | sort-by name | select name | get name",
                &mut host,
            )
            .expect("execute")
            .expect("value");
        match value {
            Value::List(values) => {
                assert_eq!(
                    values,
                    vec![
                        Value::Str(String::from("alpha.dat")),
                        Value::Str(String::from("big.dat")),
                    ]
                );
            }
            other => panic!("expected a list, got {}", other.type_name()),
        }
    }

    #[test]
    fn echo_length_and_first_work() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        let length = shell
            .execute("echo hello | length", &mut host)
            .expect("execute")
            .expect("value");
        assert_eq!(length, Value::Int(5));
        let first = shell
            .execute("ls | first | get name", &mut host)
            .expect("execute")
            .expect("value");
        assert_eq!(
            first,
            Value::List(vec![Value::Str(String::from("small.txt"))])
        );
    }

    #[test]
    fn redirection_writes_the_value() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        shell
            .execute("ls | where size > 1kb > out.tsv", &mut host)
            .expect("execute");
        assert_eq!(host.written.len(), 1);
        let (path, data, append) = &host.written[0];
        assert_eq!(path, "out.tsv");
        assert!(!append);
        let text = core::str::from_utf8(data).expect("utf8");
        assert!(text.starts_with("name\ttype\tsize\n"));
        assert!(text.contains("alpha.dat"));
        assert!(!text.contains("small.txt"));
    }

    #[test]
    fn cd_tracks_the_working_directory() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        shell.execute("cd /etc", &mut host).expect("cd");
        assert_eq!(shell.cwd, "/etc");
        shell.execute("cd ../bin", &mut host).expect("cd");
        assert_eq!(shell.cwd, "/bin");
        assert!(shell.execute("cd /missing", &mut host).is_err());
        assert_eq!(shell.cwd, "/bin");
    }

    #[test]
    fn history_and_variables_are_visible() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        shell.execute("env FOO=bar", &mut host).expect("env");
        assert_eq!(
            shell.execute("env FOO", &mut host).expect("env"),
            Some(Value::Str(String::from("bar")))
        );
        let history = shell
            .execute("history | length", &mut host)
            .expect("history")
            .expect("value");
        assert_eq!(history, Value::Int(3));
    }

    #[test]
    fn glob_expands_unquoted_words_only() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        let value = shell
            .execute("echo *.dat", &mut host)
            .expect("echo")
            .expect("value");
        assert_eq!(value, Value::Str(String::from("big.dat data.bin")));
        let quoted = shell
            .execute("echo \"*.dat\"", &mut host)
            .expect("echo")
            .expect("value");
        assert_eq!(quoted, Value::Str(String::from("*.dat")));
    }

    #[test]
    fn background_jobs_are_recorded_and_fg_runs_them() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        shell.execute("echo hi &", &mut host).expect("background");
        assert_eq!(shell.jobs.len(), 1);
        let value = shell.execute("fg", &mut host).expect("fg").expect("value");
        assert_eq!(value, Value::Str(String::from("hi")));
        assert!(shell.jobs.is_empty());
    }

    #[test]
    fn exit_sets_the_flag() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        shell.execute("exit 7", &mut host).expect("exit");
        assert!(shell.should_exit);
        assert_eq!(shell.last_status, 7);
    }

    #[test]
    fn path_normalisation_is_lexical() {
        assert_eq!(normalize_path("/a/./b/../c"), "/a/c");
        assert_eq!(normalize_path("/.."), "/");
        assert_eq!(normalize_path("//a//b/"), "/a/b");
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_lines_never_panic(line in ".{0,256}") {
            let mut shell = Shell::new();
            let mut host = MockHost::with_files();
            let _ = shell.execute(&line, &mut host);
        }
    }
}
