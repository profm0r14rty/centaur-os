//! Shell evaluation: builtins, pipelines, scripts, and jobs.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::lexer::{lex, Word};
use crate::parser::{self, Command, Connector, ListItem, Pipeline, Redirect, Statement};
use crate::value::{compare, parse_duration, parse_size, render_table, Table, Value};

/// The result of running one external program.
#[derive(Clone, Debug, PartialEq)]
pub struct Exec {
    /// The program's structured or text output.
    pub value: Value,
    /// Its exit status.
    pub status: i32,
}

impl Exec {
    /// A successful result.
    pub fn ok(value: Value) -> Self {
        Self { value, status: 0 }
    }

    /// A status-only result.
    pub fn status(status: i32) -> Self {
        Self {
            value: Value::Str(String::new()),
            status,
        }
    }
}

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
    ) -> Result<Exec, String>;

    /// Write pipeline output to a file.
    fn write_file(&mut self, path: &str, data: &[u8], append: bool) -> Result<(), String>;

    /// Resolve a directory path, or `None` when it does not exist.
    fn canonical_dir(&mut self, path: &str) -> Option<String>;

    /// Whether `path` is a regular file (`Some(true)`), a directory
    /// (`Some(false)`), or absent (`None`).
    fn file_kind(&mut self, path: &str) -> Option<bool> {
        self.canonical_dir(path).map(|_| false)
    }

    /// Read a script or data file.
    fn read_file(&mut self, path: &str) -> Result<Vec<u8>, String> {
        let _ = path;
        Err(String::from("reading files is not supported here"))
    }

    /// Start a background job line and return its identifier.
    fn spawn_job(&mut self, line: &str) -> Result<u32, String> {
        let _ = line;
        Err(String::from("background jobs are not supported here"))
    }

    /// The status of a job, or `None` while it still runs.
    fn job_state(&mut self, id: u32) -> Option<i32> {
        let _ = id;
        None
    }

    /// Wait for a job and return its status.
    fn wait_job(&mut self, id: u32) -> Option<i32> {
        let _ = id;
        None
    }

    /// Terminate a job.
    fn kill_job(&mut self, id: u32) -> Result<(), String> {
        let _ = id;
        Err(String::from("killing jobs is not supported here"))
    }

    /// Terminate the currently running foreground programs.
    fn kill_foreground(&mut self) -> Result<(), String> {
        Ok(())
    }

    /// Expand a glob pattern. The default returns the pattern unchanged.
    fn glob(&mut self, pattern: &str) -> Vec<String> {
        vec![String::from(pattern)]
    }

    /// The process environment as name/value pairs.
    fn environment(&mut self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Commands available outside the shell builtins, as `(name, summary)`.
    fn tool_help(&mut self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Ask the host to power the machine off.
    fn power_off(&mut self) -> Result<(), String> {
        Err(String::from("shutdown is not available here"))
    }

    /// Ask the host to reset the machine.
    fn reboot(&mut self) -> Result<(), String> {
        Err(String::from("reboot is not available here"))
    }

    /// Report a command diagnostic without aborting the command list.
    fn report(&mut self, message: &str) {
        let _ = message;
    }
}

/// One background job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    /// Host-assigned identifier.
    pub id: u32,
    /// Source line used to re-run it with `bg`.
    pub line: String,
    /// Exit status once complete.
    pub status: Option<i32>,
}

/// One shell function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    /// Parameter names.
    pub params: Vec<String>,
    /// Body statements.
    pub body: Vec<Statement>,
}

/// One interactive shell session.
pub struct Shell {
    /// Current directory, always absolute.
    pub cwd: String,
    /// Shell variables.
    pub variables: BTreeMap<String, Value>,
    /// Command history, oldest first.
    pub history: Vec<String>,
    /// Background jobs.
    pub jobs: Vec<Job>,
    /// Set by `exit`.
    pub should_exit: bool,
    /// Status of the last command.
    pub last_status: i32,
    /// Defined functions.
    pub functions: BTreeMap<String, Function>,
    /// Current function call depth.
    call_depth: usize,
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
            functions: BTreeMap::new(),
            call_depth: 0,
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
        let tokens = lex(trimmed).map_err(|error| error.message)?;
        let items = parser::parse(&tokens)?;
        self.run_list(&items, host)
    }

    /// Execute a script in this shell.
    pub fn execute_script(
        &mut self,
        text: &str,
        host: &mut dyn Host,
    ) -> Result<Option<Value>, String> {
        let tokens = lex(text).map_err(|error| error.message)?;
        let statements = parser::parse_script(&tokens)?;
        self.run_statements(&statements, host)
    }

    /// Stop the running foreground job (Ctrl-C).
    pub fn cancel_foreground(&mut self, host: &mut dyn Host) {
        if let Err(error) = host.kill_foreground() {
            host.report(&error);
        }
        self.last_status = 130;
    }

    /// Run a command list with `&&`, `||`, and `;` semantics.
    fn run_list(
        &mut self,
        items: &[ListItem],
        host: &mut dyn Host,
    ) -> Result<Option<Value>, String> {
        let mut result = None;
        for item in items {
            if self.should_exit {
                break;
            }
            let should_run = match item.connector {
                Connector::Always => true,
                Connector::And => self.last_status == 0,
                Connector::Or => self.last_status != 0,
            };
            if !should_run {
                continue;
            }
            if item.pipeline.background {
                let line = item.pipeline.to_source();
                match host.spawn_job(&line) {
                    Ok(id) => {
                        self.jobs.push(Job {
                            id,
                            line,
                            status: None,
                        });
                        self.last_status = 0;
                        result = None;
                    }
                    Err(error) => {
                        host.report(&error);
                        self.last_status = 1;
                        result = None;
                    }
                }
                continue;
            }
            match self.run_pipeline(&item.pipeline, host) {
                Ok((value, status)) => {
                    self.last_status = status;
                    result = value;
                }
                Err(error) => {
                    host.report(&error);
                    self.last_status = 1;
                    result = None;
                }
            }
        }
        Ok(result)
    }

    /// Execute one pipeline.
    fn run_pipeline(
        &mut self,
        pipeline: &Pipeline,
        host: &mut dyn Host,
    ) -> Result<(Option<Value>, i32), String> {
        let mut value: Option<Value> = pipeline
            .here
            .as_ref()
            .map(|word| Value::Str(self.expand_text(&word.text, host)));
        let mut status = 0;
        for command in &pipeline.commands {
            if self.should_exit {
                break;
            }
            let (next, command_status) = self.run_command(command, value, host)?;
            value = next;
            status = command_status;
        }
        if let Some(redirect) = &pipeline.redirect {
            if let Some(value) = &value {
                let path = self.expand_text(&redirect.path.text, host);
                let path = self.resolve(&path);
                host.write_file(&path, &value.to_bytes(), redirect.append)?;
            }
        }
        Ok((value, status))
    }

    /// Execute one command, feeding `input` from the previous stage.
    fn run_command(
        &mut self,
        command: &Command,
        input: Option<Value>,
        host: &mut dyn Host,
    ) -> Result<(Option<Value>, i32), String> {
        let argv = self.expand(command, host);
        let Some(name) = argv.first().cloned() else {
            return Err(String::from("empty command"));
        };
        if let Some(function) = self.functions.get(&name).cloned() {
            return self.run_function(&function, &argv[1..], host);
        }
        if is_builtin(&name) {
            return self.run_builtin(&name, &argv, input, host);
        }
        match host.run_external(&name, &argv[1..], input) {
            Ok(exec) => Ok((Some(exec.value), exec.status)),
            Err(error) => {
                host.report(&format!("{name}: {error}"));
                Ok((None, 1))
            }
        }
    }

    /// Expand variables and globs in every word.
    fn expand(&mut self, command: &Command, host: &mut dyn Host) -> Vec<String> {
        let mut out = Vec::new();
        for word in &command.argv {
            let text = if word.expand {
                self.expand_text(&word.text, host)
            } else {
                word.text.clone()
            };
            if !word.quoted && (text.contains('*') || text.contains('?')) {
                let mut matches = host.glob(&text);
                if matches.is_empty() {
                    out.push(text);
                } else {
                    matches.sort();
                    out.extend(matches);
                }
            } else {
                out.push(text);
            }
        }
        out
    }

    /// Expand `$name`, `${name}`, and `$?` in one word.
    fn expand_text(&mut self, text: &str, host: &mut dyn Host) -> String {
        let characters: Vec<char> = text.chars().collect();
        let mut out = String::new();
        let mut index = 0usize;
        while index < characters.len() {
            if characters[index] != '$' {
                out.push(characters[index]);
                index += 1;
                continue;
            }
            let Some(next) = characters.get(index + 1).copied() else {
                out.push('$');
                break;
            };
            match next {
                '?' => {
                    out.push_str(&format!("{}", self.last_status));
                    index += 2;
                }
                '$' => {
                    out.push('$');
                    index += 2;
                }
                '{' => {
                    let mut end = index + 2;
                    while end < characters.len() && characters[end] != '}' {
                        end += 1;
                    }
                    if end >= characters.len() {
                        out.push('$');
                        index += 1;
                        continue;
                    }
                    let name: String = characters[index + 2..end].iter().collect();
                    out.push_str(&self.lookup(&name, host));
                    index = end + 1;
                }
                character if character.is_ascii_alphanumeric() || character == '_' => {
                    let mut end = index + 1;
                    while end < characters.len()
                        && (characters[end].is_ascii_alphanumeric() || characters[end] == '_')
                    {
                        end += 1;
                    }
                    let name: String = characters[index + 1..end].iter().collect();
                    out.push_str(&self.lookup(&name, host));
                    index = end;
                }
                other => {
                    out.push('$');
                    out.push(other);
                    index += 2;
                }
            }
        }
        out
    }

    /// Resolve one variable, falling back to the process environment.
    fn lookup(&mut self, name: &str, host: &mut dyn Host) -> String {
        if name == "?" {
            return format!("{}", self.last_status);
        }
        if let Some(value) = self.variables.get(name) {
            return value.display();
        }
        host.environment()
            .into_iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
            .unwrap_or_default()
    }

    /// Run a user-defined function.
    fn run_function(
        &mut self,
        function: &Function,
        args: &[String],
        host: &mut dyn Host,
    ) -> Result<(Option<Value>, i32), String> {
        if self.call_depth >= 64 {
            return Err(String::from("function call depth exceeded"));
        }
        let saved: Vec<(String, Option<Value>)> = function
            .params
            .iter()
            .map(|name| (name.clone(), self.variables.get(name).cloned()))
            .collect();
        for (index, name) in function.params.iter().enumerate() {
            let value = Value::Str(args.get(index).cloned().unwrap_or_default());
            self.variables.insert(name.clone(), value);
        }
        self.call_depth += 1;
        let result = self.run_statements(&function.body, host);
        self.call_depth -= 1;
        for (name, old) in saved {
            match old {
                Some(value) => {
                    self.variables.insert(name, value);
                }
                None => {
                    self.variables.remove(&name);
                }
            }
        }
        let value = result?;
        Ok((value, self.last_status))
    }

    fn run_statements(
        &mut self,
        statements: &[Statement],
        host: &mut dyn Host,
    ) -> Result<Option<Value>, String> {
        let mut result = None;
        for statement in statements {
            if self.should_exit {
                break;
            }
            match statement {
                Statement::List(items) => {
                    result = self.run_list(items, host)?;
                }
                Statement::If {
                    condition,
                    then_body,
                    else_body,
                } => {
                    self.run_list(condition, host)?;
                    let body = if self.last_status == 0 {
                        then_body
                    } else {
                        else_body
                    };
                    result = self.run_statements(body, host)?;
                }
                Statement::For { name, values, body } => {
                    for word in values {
                        if self.should_exit {
                            break;
                        }
                        let value = self.expand_one(word, host);
                        let old = self.variables.insert(name.clone(), Value::Str(value));
                        result = self.run_statements(body, host)?;
                        match old {
                            Some(value) => {
                                self.variables.insert(name.clone(), value);
                            }
                            None => {
                                self.variables.remove(name);
                            }
                        }
                    }
                }
                Statement::While { condition, body } => {
                    let mut iterations = 0usize;
                    loop {
                        if self.should_exit {
                            break;
                        }
                        self.run_list(condition, host)?;
                        if self.last_status != 0 {
                            break;
                        }
                        result = self.run_statements(body, host)?;
                        iterations += 1;
                        if iterations >= 100_000 {
                            return Err(String::from("while: iteration limit exceeded"));
                        }
                    }
                }
                Statement::Def { name, params, body } => {
                    self.functions.insert(
                        name.clone(),
                        Function {
                            params: params.clone(),
                            body: body.clone(),
                        },
                    );
                    self.last_status = 0;
                    result = None;
                }
            }
        }
        Ok(result)
    }

    /// Expand one script word, applying globbing when unquoted.
    fn expand_one(&mut self, word: &Word, host: &mut dyn Host) -> String {
        let text = if word.expand {
            self.expand_text(&word.text, host)
        } else {
            word.text.clone()
        };
        if !word.quoted && (text.contains('*') || text.contains('?')) {
            let mut matches = host.glob(&text);
            matches.sort();
            if let Some(first) = matches.into_iter().next() {
                return first;
            }
        }
        text
    }

    /// Run a builtin, or return `None` when `name` is external.
    fn run_builtin(
        &mut self,
        name: &str,
        argv: &[String],
        input: Option<Value>,
        host: &mut dyn Host,
    ) -> Result<(Option<Value>, i32), String> {
        match name {
            "cd" => {
                let target = argv.get(1).map(String::as_str).unwrap_or("/");
                let path = self.resolve(target);
                match host.canonical_dir(&path) {
                    Some(path) => {
                        self.cwd = path;
                        Ok((None, 0))
                    }
                    None => Err(format!("cd: no such directory: {target}")),
                }
            }
            "ls" => {
                let target = argv
                    .get(1)
                    .map(|path| self.resolve(path))
                    .unwrap_or_else(|| self.cwd.clone());
                Ok((Some(Value::Table(host.list_dir(&target)?)), 0))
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
                Ok((Some(Value::Table(Table::new(table.columns, rows))), 0))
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
                Ok((Some(Value::Table(table)), 0))
            }
            "select" => {
                let table = expect_table(input, "select")?;
                let fields: Vec<String> = argv[1..].to_vec();
                if fields.is_empty() {
                    return Err(String::from("select: need at least one column"));
                }
                Ok((Some(Value::Table(table.select(&fields))), 0))
            }
            "get" => {
                let key = argv.get(1).ok_or("get: need a field or index")?;
                Ok((Some(get_value(input, key)?), 0))
            }
            "each" => {
                let key = argv.get(1).ok_or("each: need a field")?;
                let table = expect_table(input, "each")?;
                let column = table
                    .column(key)
                    .ok_or_else(|| format!("each: no column `{key}`"))?;
                Ok((
                    Some(Value::List(
                        table.rows.iter().map(|row| row[column].clone()).collect(),
                    )),
                    0,
                ))
            }
            "first" => {
                let value = input.ok_or("first: no input")?;
                Ok((
                    Some(match value {
                        Value::Table(mut table) => {
                            table.rows.truncate(1);
                            Value::Table(table)
                        }
                        Value::List(values) => values
                            .into_iter()
                            .next()
                            .unwrap_or(Value::Str(String::new())),
                        other => other,
                    }),
                    0,
                ))
            }
            "last" => {
                let value = input.ok_or("last: no input")?;
                Ok((
                    Some(match value {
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
                    }),
                    0,
                ))
            }
            "length" => {
                let value = input.ok_or("length: no input")?;
                Ok((
                    Some(Value::Int(match value {
                        Value::Table(table) => table.rows.len() as i64,
                        Value::List(values) => values.len() as i64,
                        Value::Str(text) | Value::Path(text) => text.chars().count() as i64,
                        Value::Bytes(bytes) => bytes.len() as i64,
                        _ => 1,
                    })),
                    0,
                ))
            }
            "echo" => {
                if argv.len() == 1 {
                    Ok((Some(input.unwrap_or(Value::Str(String::new()))), 0))
                } else {
                    Ok((Some(Value::Str(argv[1..].join(" "))), 0))
                }
            }
            "true" => Ok((Some(Value::Bool(true)), 0)),
            "false" => Ok((Some(Value::Bool(false)), 1)),
            "test" => {
                let passed = self.run_test(&argv[1..], host);
                Ok((Some(Value::Bool(passed)), if passed { 0 } else { 1 }))
            }
            "let" => {
                let value = self.run_let(&argv[1..], host)?;
                Ok((Some(value), 0))
            }
            "source" => {
                let path = argv.get(1).ok_or("source: need a file")?;
                let path = self.resolve(path);
                let bytes = host.read_file(&path)?;
                let text = String::from_utf8(bytes)
                    .map_err(|_| String::from("source: file is not UTF-8"))?;
                let value = self.execute_script(&text, host)?;
                Ok((value, self.last_status))
            }
            "shutdown" => {
                host.power_off()?;
                Ok((None, 0))
            }
            "reboot" => {
                host.reboot()?;
                Ok((None, 0))
            }
            "help" => {
                let mut table = help_table();
                for (name, summary) in host.tool_help() {
                    table
                        .rows
                        .push(alloc::vec![Value::Str(name), Value::Str(summary),]);
                }
                if let Some(name) = argv.get(1) {
                    if let Some(row) = table.rows.iter().find(|row| {
                        matches!(row.first(), Some(Value::Str(candidate)) if candidate == name)
                    }) {
                        return Ok((
                            Some(Value::Str(format!("{}: {}", name, row[1].display()))),
                            0,
                        ));
                    }
                    return Err(format!("help: unknown command `{name}`"));
                }
                Ok((Some(Value::Table(table)), 0))
            }
            "history" => Ok((
                Some(Value::List(
                    self.history
                        .iter()
                        .map(|line| Value::Str(line.clone()))
                        .collect(),
                )),
                0,
            )),
            "env" => {
                if argv.len() == 1 {
                    let mut rows = Vec::new();
                    for (name, value) in host.environment() {
                        rows.push(vec![Value::Str(name), Value::Str(value)]);
                    }
                    Ok((
                        Some(Value::Table(Table::new(
                            vec![String::from("name"), String::from("value")],
                            rows,
                        ))),
                        0,
                    ))
                } else if let Some((name, value)) = argv[1].split_once('=') {
                    self.variables
                        .insert(String::from(name), Value::Str(String::from(value)));
                    Ok((Some(Value::Str(String::from(value))), 0))
                } else if let Some(value) = self.variables.get(&argv[1]) {
                    Ok((Some(value.clone()), 0))
                } else {
                    let name = &argv[1];
                    Ok((
                        host.environment()
                            .into_iter()
                            .find(|(key, _)| key == name)
                            .map(|(_, value)| Value::Str(value)),
                        0,
                    ))
                }
            }
            "variables" => {
                let rows = self
                    .variables
                    .iter()
                    .map(|(name, value)| vec![Value::Str(name.clone()), value.clone()])
                    .collect();
                Ok((
                    Some(Value::Table(Table::new(
                        vec![String::from("name"), String::from("value")],
                        rows,
                    ))),
                    0,
                ))
            }
            "jobs" => {
                for job in &mut self.jobs {
                    if job.status.is_none() {
                        job.status = host.job_state(job.id);
                    }
                }
                let rows = self
                    .jobs
                    .iter()
                    .map(|job| {
                        let status = match job.status {
                            Some(status) => format!("done {status}"),
                            None => String::from("running"),
                        };
                        vec![
                            Value::Int(job.id as i64),
                            Value::Str(job.line.clone()),
                            Value::Str(status),
                        ]
                    })
                    .collect();
                Ok((
                    Some(Value::Table(Table::new(
                        vec![
                            String::from("id"),
                            String::from("line"),
                            String::from("status"),
                        ],
                        rows,
                    ))),
                    0,
                ))
            }
            "fg" => {
                let Some(index) = select_job(&self.jobs, argv.get(1)) else {
                    return Err(String::from("fg: no such job"));
                };
                let id = self.jobs[index].id;
                let status = match self.jobs[index].status {
                    Some(status) => status,
                    None => host.wait_job(id).unwrap_or(-1),
                };
                self.jobs[index].status = Some(status);
                Ok((Some(Value::Int(status as i64)), status))
            }
            "bg" => {
                let Some(index) = select_job(&self.jobs, argv.get(1)) else {
                    return Err(String::from("bg: no such job"));
                };
                if self.jobs[index].status.is_none() {
                    return Ok((Some(Value::Int(self.jobs[index].id as i64)), 0));
                }
                let line = self.jobs[index].line.clone();
                let id = host.spawn_job(&line)?;
                self.jobs[index].id = id;
                self.jobs[index].status = None;
                Ok((Some(Value::Int(id as i64)), 0))
            }
            "kill" => {
                let Some(index) = select_job(&self.jobs, argv.get(1)) else {
                    return Err(String::from("kill: no such job"));
                };
                host.kill_job(self.jobs[index].id)?;
                Ok((None, 0))
            }
            "exit" => {
                self.should_exit = true;
                let status = argv
                    .get(1)
                    .and_then(|value| value.parse::<i32>().ok())
                    .unwrap_or(0);
                self.last_status = status;
                Ok((Some(Value::Int(status as i64)), status))
            }
            _ => Ok((None, 0)),
        }
    }

    /// Evaluate the `test` builtin.
    fn run_test(&mut self, args: &[String], host: &mut dyn Host) -> bool {
        match args {
            [] => false,
            [value] => !value.is_empty(),
            [flag, path] if flag == "-e" => host.file_kind(&self.resolve(path)).is_some(),
            [flag, path] if flag == "-f" => host.file_kind(&self.resolve(path)) == Some(true),
            [flag, path] if flag == "-d" => host.file_kind(&self.resolve(path)) == Some(false),
            [flag, value] if flag == "-z" => value.is_empty(),
            [flag, value] if flag == "-n" => !value.is_empty(),
            [left, operator, right] => match operator.as_str() {
                "=" => left == right,
                "!=" => left != right,
                "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => {
                    let left = left.parse::<i64>().ok();
                    let right = right.parse::<i64>().ok();
                    match (left, right) {
                        (Some(left), Some(right)) => match operator.as_str() {
                            "-eq" => left == right,
                            "-ne" => left != right,
                            "-lt" => left < right,
                            "-le" => left <= right,
                            "-gt" => left > right,
                            _ => left >= right,
                        },
                        _ => false,
                    }
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Evaluate `let NAME = EXPR`.
    fn run_let(&mut self, args: &[String], _host: &mut dyn Host) -> Result<Value, String> {
        let (name, expression) = if let Some(first) = args.first() {
            if let Some((name, value)) = first.split_once('=') {
                if !name.is_empty() {
                    let mut expression = vec![String::from(value)];
                    expression.extend_from_slice(&args[1..]);
                    (String::from(name), expression)
                } else {
                    return Err(String::from("let: need a variable name"));
                }
            } else if args.get(1).map(String::as_str) == Some("=") {
                if args.len() < 3 {
                    return Err(String::from("let: need a value"));
                }
                (first.clone(), args[2..].to_vec())
            } else {
                return Err(String::from("let: use `let NAME = VALUE`"));
            }
        } else {
            return Err(String::from("let: need a variable name"));
        };
        let value = evaluate_expression(&expression);
        self.variables.insert(name, value.clone());
        Ok(value)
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
            | "true"
            | "false"
            | "test"
            | "let"
            | "source"
            | "help"
            | "history"
            | "env"
            | "variables"
            | "jobs"
            | "fg"
            | "bg"
            | "kill"
            | "shutdown"
            | "reboot"
            | "exit"
    )
}

/// Choose a job by `%id`, bare `id`, or the most recent when absent.
fn select_job(jobs: &[Job], argument: Option<&String>) -> Option<usize> {
    match argument {
        None => jobs.len().checked_sub(1),
        Some(value) => {
            let value = value.strip_prefix('%').unwrap_or(value);
            let id: u32 = value.parse().ok()?;
            jobs.iter().position(|job| job.id == id)
        }
    }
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

/// Evaluate a `let` expression: integer arithmetic or a joined string.
fn evaluate_expression(words: &[String]) -> Value {
    if words.len() == 1 {
        return parse_literal(&words[0]);
    }
    if words.len() == 3 {
        let left = words[0].parse::<i64>();
        let right = words[2].parse::<i64>();
        if let (Ok(left), Ok(right)) = (left, right) {
            let result = match words[1].as_str() {
                "+" => left.checked_add(right),
                "-" => left.checked_sub(right),
                "*" => left.checked_mul(right),
                "/" if right != 0 => left.checked_div(right),
                "%" if right != 0 => left.checked_rem(right),
                _ => None,
            };
            if let Some(result) = result {
                return Value::Int(result);
            }
        }
    }
    Value::Str(words.join(" "))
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
        ("true/false", "set a success/failure status"),
        ("test", "compare strings, numbers, or paths"),
        ("let", "let NAME = VALUE (integer arithmetic)"),
        ("source", "run a script in this shell"),
        ("help", "this table"),
        ("history", "command history"),
        ("env", "read or set shell variables"),
        ("variables", "list shell variables"),
        ("jobs", "background jobs"),
        ("fg", "wait for a background job"),
        ("bg", "restart a finished job in the background"),
        ("kill", "terminate a background job"),
        ("shutdown", "power the machine off"),
        ("reboot", "reset the machine"),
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
    if redirect.path.text.starts_with('/') {
        normalize_path(&redirect.path.text)
    } else {
        normalize_path(&format!(
            "{}/{}",
            cwd.trim_end_matches('/'),
            redirect.path.text
        ))
    }
}

/// The words of a command with quoting removed.
pub fn command_words(command: &Command) -> Vec<&str> {
    command.argv.iter().map(|word| word.text.as_str()).collect()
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
        scripts: Vec<(String, Vec<u8>)>,
        messages: Vec<String>,
        jobs: Vec<Option<i32>>,
        killed: Vec<u32>,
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
                scripts: Vec::new(),
                messages: Vec::new(),
                jobs: Vec::new(),
                killed: Vec::new(),
            }
        }

        fn add_script(&mut self, path: &str, text: &str) {
            self.scripts
                .push((String::from(path), text.as_bytes().to_vec()));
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
            input: Option<Value>,
        ) -> Result<Exec, String> {
            match name {
                "cat" => Ok(Exec::ok(input.unwrap_or(Value::Str(String::new())))),
                "fail" => Ok(Exec::status(3)),
                _ => Ok(Exec::ok(Value::Str(format!("external:{name}")))),
            }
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

        fn file_kind(&mut self, path: &str) -> Option<bool> {
            if self
                .files
                .iter()
                .any(|(name, _)| path.ends_with(name.as_str()))
            {
                Some(true)
            } else if path == "/missing" {
                None
            } else {
                Some(false)
            }
        }

        fn read_file(&mut self, path: &str) -> Result<Vec<u8>, String> {
            self.scripts
                .iter()
                .find(|(name, _)| name == path)
                .map(|(_, data)| data.clone())
                .ok_or_else(|| format!("{path}: not found"))
        }

        fn spawn_job(&mut self, _line: &str) -> Result<u32, String> {
            self.jobs.push(None);
            Ok(self.jobs.len() as u32)
        }

        fn job_state(&mut self, id: u32) -> Option<i32> {
            self.jobs.get(id as usize - 1).copied().flatten()
        }

        fn wait_job(&mut self, id: u32) -> Option<i32> {
            if let Some(slot) = self.jobs.get_mut(id as usize - 1) {
                *slot = Some(0);
            }
            Some(0)
        }

        fn kill_job(&mut self, id: u32) -> Result<(), String> {
            self.killed.push(id);
            Ok(())
        }

        fn kill_foreground(&mut self) -> Result<(), String> {
            self.killed.push(0);
            Ok(())
        }

        fn glob(&mut self, _pattern: &str) -> Vec<String> {
            self.globbed.clone()
        }

        fn environment(&mut self) -> Vec<(String, String)> {
            vec![(String::from("HOME"), String::from("/"))]
        }

        fn tool_help(&mut self) -> Vec<(String, String)> {
            vec![(String::from("demo"), String::from("demo utility"))]
        }

        fn report(&mut self, message: &str) {
            self.messages.push(String::from(message));
        }
    }

    fn table_names(value: &Value) -> Vec<String> {
        match value {
            Value::Table(table) => table.rows.iter().map(|row| row[0].display()).collect(),
            other => panic!("expected a table, got {}", other.type_name()),
        }
    }

    #[test]
    fn help_lists_builtins_and_host_tools() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        let value = shell
            .execute("help", &mut host)
            .expect("execute")
            .expect("value");
        let names = table_names(&value);
        assert!(names.contains(&String::from("cd")));
        assert!(names.contains(&String::from("demo")));
        let summary = shell
            .execute("help demo", &mut host)
            .expect("execute")
            .expect("value");
        assert_eq!(summary, Value::Str(String::from("demo: demo utility")));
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
    fn connectors_and_status() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        let value = shell
            .execute("false && echo no || echo yes", &mut host)
            .expect("execute")
            .expect("value");
        assert_eq!(value, Value::Str(String::from("yes")));
        assert_eq!(shell.last_status, 0);
        shell
            .execute("fail ; echo after", &mut host)
            .expect("execute");
        assert_eq!(shell.last_status, 0);
    }

    #[test]
    fn dollar_status_expands() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        shell.execute("false", &mut host).expect("false");
        let value = shell
            .execute("echo $?", &mut host)
            .expect("echo")
            .expect("value");
        assert_eq!(value, Value::Str(String::from("1")));
    }

    #[test]
    fn here_strings_feed_the_first_stage() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        let value = shell
            .execute("cat <<< hello", &mut host)
            .expect("execute")
            .expect("value");
        assert_eq!(value, Value::Str(String::from("hello")));
    }

    #[test]
    fn let_and_test_work() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        shell.execute("let n = 2 + 3", &mut host).expect("let");
        assert_eq!(shell.variables.get("n"), Some(&Value::Int(5)));
        let value = shell
            .execute("test $n -eq 5 && echo five", &mut host)
            .expect("test")
            .expect("value");
        assert_eq!(value, Value::Str(String::from("five")));
    }

    #[test]
    fn scripts_run_if_for_while_and_def() {
        let script = "\
let n = 0
if test $n -eq 0 {
  echo zero
}
for x in a b {
  let n = $n + 1
}
while test $n -lt 3 {
  let n = $n + 1
}
def greet(name) {
  echo hi $name
}
greet world
";
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        let value = shell
            .execute_script(script, &mut host)
            .expect("script")
            .expect("value");
        assert_eq!(value, Value::Str(String::from("hi world")));
        assert_eq!(shell.variables.get("n"), Some(&Value::Int(3)));
    }

    #[test]
    fn source_runs_in_the_same_shell() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        host.add_script("/lib.cen", "let x = 7\n");
        shell.execute("source /lib.cen", &mut host).expect("source");
        assert_eq!(shell.variables.get("x"), Some(&Value::Int(7)));
    }

    #[test]
    fn background_jobs_are_recorded_and_fgbg_kill_work() {
        let mut shell = Shell::new();
        let mut host = MockHost::with_files();
        shell.execute("echo hi &", &mut host).expect("background");
        assert_eq!(shell.jobs.len(), 1);
        let value = shell.execute("fg", &mut host).expect("fg").expect("value");
        assert_eq!(value, Value::Int(0));
        shell.execute("kill %1", &mut host).expect("kill");
        assert_eq!(host.killed, vec![1]);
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
        assert_eq!(path, "/out.tsv");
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
        shell.execute("cd /missing", &mut host).expect("reported");
        assert_eq!(shell.last_status, 1);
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

        #[test]
        fn arbitrary_scripts_never_panic(script in ".{0,512}") {
            let mut shell = Shell::new();
            let mut host = MockHost::with_files();
            let _ = shell.execute_script(&script, &mut host);
        }
    }
}
