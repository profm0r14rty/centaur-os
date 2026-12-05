//! `/etc/boot.toml`: PID 1 boot configuration.
//!
//! The parser understands a deliberately small TOML subset: comments, blank
//! lines, `[console]` and `[shell]` tables, repeated `[[service]]` tables,
//! booleans, quoted strings, and single-line string arrays. There are no
//! integers, floats, dates, inline tables, or multi-line strings.
//!
//! ```text
//! [console]
//! serial = true
//! framebuffer = true
//!
//! [shell]
//! autologin = true
//! restart = true
//! path = "/bin/shell"
//!
//! [[service]]
//! name = "chttpd"
//! path = "/bin/chttpd"
//! args = ["net"]
//! net = true
//! ```

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;

#[cfg(test)]
extern crate std;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// One parse or validation error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    /// One-based line number, or zero for a whole-file error.
    pub line: usize,
    /// Human-readable description.
    pub message: String,
}

impl Error {
    fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            write!(formatter, "{}", self.message)
        } else {
            write!(formatter, "line {}: {}", self.line, self.message)
        }
    }
}

/// Console sinks PID 1 should enable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsoleTargets {
    /// Keep the serial console enabled.
    pub serial: bool,
    /// Keep the framebuffer text console enabled.
    pub framebuffer: bool,
}

impl Default for ConsoleTargets {
    fn default() -> Self {
        Self {
            serial: true,
            framebuffer: true,
        }
    }
}

/// Interactive shell configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellConfig {
    /// Start the shell without a login prompt. Phase 18 replaces this.
    pub autologin: bool,
    /// Restart the shell when it exits.
    pub restart: bool,
    /// Absolute path to the shell binary.
    pub path: String,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            autologin: true,
            restart: true,
            path: String::from("/bin/shell"),
        }
    }
}

/// One service started before the interactive shell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Service {
    /// Stable service name, used in diagnostics.
    pub name: String,
    /// Absolute path to the executable.
    pub path: String,
    /// Arguments passed to the service.
    pub args: Vec<String>,
    /// Give the service the inherited network capability.
    pub net: bool,
}

/// Parsed boot configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootConfig {
    /// Console sinks.
    pub console: ConsoleTargets,
    /// Interactive shell policy.
    pub shell: ShellConfig,
    /// Services to start before the shell.
    pub services: Vec<Service>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Root,
    Console,
    Shell,
    Service,
}

/// Parse `/etc/boot.toml`.
pub fn parse(text: &str) -> Result<BootConfig, Error> {
    let mut config = BootConfig::default();
    let mut section = Section::Root;
    let mut service: Option<Service> = None;

    for (index, raw) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[service]]" {
            finish_service(&mut config, &mut service, line_number)?;
            section = Section::Service;
            service = Some(Service::default());
            continue;
        }
        if line.starts_with("[[") {
            return Err(Error::new(line_number, "unknown array-of-tables"));
        }
        if line.starts_with('[') {
            finish_service(&mut config, &mut service, line_number)?;
            section = match line {
                "[console]" => Section::Console,
                "[shell]" => Section::Shell,
                _ => return Err(Error::new(line_number, "unknown table")),
            };
            continue;
        }
        let (key, value) = split_assignment(line)
            .ok_or_else(|| Error::new(line_number, "expected `key = value`"))?;
        match section {
            Section::Root => {
                return Err(Error::new(
                    line_number,
                    "keys must appear inside [console], [shell], or [[service]]",
                ));
            }
            Section::Console => match key {
                "serial" => config.console.serial = parse_bool(value, line_number)?,
                "framebuffer" => config.console.framebuffer = parse_bool(value, line_number)?,
                _ => {
                    return Err(Error::new(
                        line_number,
                        format!("unknown console key `{key}`"),
                    ))
                }
            },
            Section::Shell => match key {
                "autologin" => config.shell.autologin = parse_bool(value, line_number)?,
                "restart" => config.shell.restart = parse_bool(value, line_number)?,
                "path" => config.shell.path = parse_string(value, line_number)?,
                _ => {
                    return Err(Error::new(
                        line_number,
                        format!("unknown shell key `{key}`"),
                    ))
                }
            },
            Section::Service => {
                let service = service
                    .as_mut()
                    .ok_or_else(|| Error::new(line_number, "service keys outside [[service]]"))?;
                match key {
                    "name" => service.name = parse_string(value, line_number)?,
                    "path" => service.path = parse_string(value, line_number)?,
                    "args" => service.args = parse_string_array(value, line_number)?,
                    "net" => service.net = parse_bool(value, line_number)?,
                    _ => {
                        return Err(Error::new(
                            line_number,
                            format!("unknown service key `{key}`"),
                        ))
                    }
                }
            }
        }
    }
    finish_service(&mut config, &mut service, 0)?;

    if !config.shell.path.starts_with('/') {
        return Err(Error::new(0, "shell.path must be absolute"));
    }
    Ok(config)
}

fn finish_service(
    config: &mut BootConfig,
    service: &mut Option<Service>,
    line: usize,
) -> Result<(), Error> {
    let Some(mut current) = service.take() else {
        return Ok(());
    };
    if current.name.is_empty() {
        return Err(Error::new(line, "service.name must not be empty"));
    }
    if !current.path.starts_with('/') {
        return Err(Error::new(line, "service.path must be absolute"));
    }
    if config.services.iter().any(|s| s.name == current.name) {
        return Err(Error::new(
            line,
            format!("duplicate service name `{}`", current.name),
        ));
    }
    if current.args.is_empty() {
        // Keep the struct allocation small for the common case.
        current.args = Vec::new();
    }
    config.services.push(current);
    Ok(())
}

/// Remove a `#` comment that is outside a string.
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_string = false;
    let mut escaped = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
        } else if byte == b'#' {
            return &line[..index];
        }
        index += 1;
    }
    line
}

fn split_assignment(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    Some((key.trim(), value.trim()))
}

fn parse_bool(value: &str, line: usize) -> Result<bool, Error> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(Error::new(line, "expected true or false")),
    }
}

fn parse_string(value: &str, line: usize) -> Result<String, Error> {
    let bytes = value.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return Err(Error::new(line, "expected a quoted string"));
    }
    let mut output = String::new();
    let mut escaped = false;
    for byte in &bytes[1..bytes.len() - 1] {
        if escaped {
            output.push(match byte {
                b'"' => '"',
                b'\\' => '\\',
                b'n' => '\n',
                b't' => '\t',
                _ => return Err(Error::new(line, "unsupported escape sequence")),
            });
            escaped = false;
        } else if *byte == b'\\' {
            escaped = true;
        } else if *byte == b'"' {
            return Err(Error::new(line, "unescaped quote inside string"));
        } else {
            output.push(char::from(*byte));
        }
    }
    if escaped {
        return Err(Error::new(line, "trailing backslash"));
    }
    Ok(output)
}

fn parse_string_array(value: &str, line: usize) -> Result<Vec<String>, Error> {
    let value = value.trim();
    if !value.starts_with('[') || !value.ends_with(']') {
        return Err(Error::new(line, "expected a string array"));
    }
    let inner = &value[1..value.len() - 1];
    let mut output = Vec::new();
    let mut start = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let bytes = inner.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
        } else if *byte == b'"' {
            in_string = true;
        } else if *byte == b',' {
            let item = inner[start..index].trim();
            if !item.is_empty() {
                output.push(parse_string(item, line)?);
            }
            start = index + 1;
        }
    }
    let item = inner[start..].trim();
    if !item.is_empty() {
        output.push(parse_string(item, line)?);
    }
    if in_string {
        return Err(Error::new(line, "unterminated string in array"));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::vec;

    #[test]
    fn defaults_are_product_boot_defaults() {
        let config = parse("").expect("empty config");
        assert!(config.console.serial);
        assert!(config.console.framebuffer);
        assert!(config.shell.autologin);
        assert!(config.shell.restart);
        assert_eq!(config.shell.path, "/bin/shell");
        assert!(config.services.is_empty());
    }

    #[test]
    fn parses_console_shell_and_services() {
        let config = parse(
            r#"
# console targets
[console]
serial = true
framebuffer = false

[shell]
autologin = true
restart = false
path = "/bin/shell"

[[service]]
name = "chttpd"
path = "/bin/chttpd"
args = ["net", "8080"]
net = true

[[service]]
name = "logcat"
path = "/bin/logcat"
args = []
net = false
"#,
        )
        .expect("valid config");
        assert!(config.console.serial);
        assert!(!config.console.framebuffer);
        assert!(config.shell.autologin);
        assert!(!config.shell.restart);
        assert_eq!(config.services.len(), 2);
        assert_eq!(config.services[0].name, "chttpd");
        assert_eq!(config.services[0].args, vec!["net", "8080"]);
        assert!(config.services[0].net);
        assert_eq!(config.services[1].name, "logcat");
        assert!(!config.services[1].net);
    }

    #[test]
    fn rejects_unknown_keys_and_relative_paths() {
        assert!(parse("[console]\nserial = yes\n").is_err());
        assert!(parse("[shell]\npath = \"bin/shell\"\n").is_err());
        assert!(parse("[[service]]\nname = \"x\"\npath = \"bin/x\"\n").is_err());
        assert!(parse("[unknown]\nx = true\n").is_err());
        assert!(parse("name = \"x\"\n").is_err());
    }

    #[test]
    fn rejects_duplicate_services() {
        let error = parse(
            r#"
[[service]]
name = "x"
path = "/bin/x"

[[service]]
name = "x"
path = "/bin/y"
"#,
        )
        .expect_err("duplicate name");
        assert!(error.message.contains("duplicate"));
    }

    #[test]
    fn comments_inside_strings_are_preserved() {
        let config = parse("[shell]\npath = \"/bin/#shell\" # comment\n").expect("valid");
        assert_eq!(config.shell.path, "/bin/#shell");
    }

    proptest! {
        #[test]
        fn arbitrary_text_never_panics(text in "\\PC*") {
            let _ = parse(&text);
        }
    }
}
