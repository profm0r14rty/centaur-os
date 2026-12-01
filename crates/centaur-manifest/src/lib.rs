//! Application manifests, capability policy, and attenuation.
//!
//! CentaurOS uses a deliberately small TOML subset: flat `key = value` pairs,
//! string arrays, booleans, comments, and `[role.<name>]` tables in the policy
//! file. There are no integers, floats, dates, inline tables, or multi-line
//! strings. The parser is `forbid(unsafe_code)` and host-tested plus fuzzed.
//!
//! A manifest asks for capabilities; `/etc/policy.toml` defines the maximum a
//! role may hold. [`attenuate`] computes `granted = requested AND policy`. An
//! application marked `optional = true` starts with the reduced set; otherwise
//! any denial refuses the launch.
//!
//! ```text
//! name = "hello"
//! version = "1.0.0"
//! role = "user"
//! optional = false
//! fs_read = ["/etc", "/bin"]
//! fs_write = []
//! net = false
//! spawn = false
//! trace = false
//! args = ["--quiet"]
//! ```

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

use centaur_net::policy::NetRule;

/// A manifest parse or validation error.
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

/// One application manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    /// Application name (required, non-empty).
    pub name: String,
    /// Semantic version `major.minor.patch` (required).
    pub version: String,
    /// Role whose policy applies (default `user`).
    pub role: String,
    /// Whether denied *required* grants reduce the launch instead of refusing.
    pub optional: bool,
    /// Requested read-only path prefixes (required).
    pub fs_read: Vec<String>,
    /// Read-only paths that may be dropped without refusing the launch.
    pub fs_read_optional: Vec<String>,
    /// Requested writable path prefixes (required).
    pub fs_write: Vec<String>,
    /// Writable paths that may be dropped without refusing the launch.
    pub fs_write_optional: Vec<String>,
    /// Requested network access (legacy coarse grant, required).
    pub net: bool,
    /// Required remote endpoints (`CIDR:port`).
    pub net_remote: Vec<NetRule>,
    /// Optional remote endpoints (`CIDR:port`).
    pub net_remote_optional: Vec<NetRule>,
    /// Required listen ports.
    pub net_listen: Vec<u16>,
    /// Optional listen ports.
    pub net_listen_optional: Vec<u16>,
    /// Requested permission to spawn processes (legacy coarse grant, required).
    pub spawn: bool,
    /// Required program paths this app may spawn.
    pub spawn_programs: Vec<String>,
    /// Optional program paths this app may spawn.
    pub spawn_programs_optional: Vec<String>,
    /// Requested tracing access (required).
    pub trace: bool,
    /// Tracing access that may be dropped without refusing the launch.
    pub trace_optional: bool,
    /// Arguments passed to `main`.
    pub args: Vec<String>,
}

/// Parse a manifest from text.
pub fn parse_manifest(text: &str) -> Result<Manifest, Error> {
    let mut manifest = Manifest {
        role: String::from("user"),
        ..Manifest::default()
    };
    let mut seen: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut saw_name = false;
    let mut saw_version = false;

    for (index, raw) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            return Err(Error::new(line_number, "manifest files do not have tables"));
        }
        let (key, value) = split_assignment(line)
            .ok_or_else(|| Error::new(line_number, "expected `key = value`"))?;
        let key = canonical_key(key)
            .ok_or_else(|| Error::new(line_number, format!("unknown key `{key}`")))?;
        if let Some(previous) = seen.insert(key, line_number) {
            return Err(Error::new(
                line_number,
                format!("duplicate key `{key}` (first on line {previous})"),
            ));
        }
        match key {
            "name" => {
                manifest.name = parse_string(value, line_number)?;
                if manifest.name.is_empty() {
                    return Err(Error::new(line_number, "name must not be empty"));
                }
                saw_name = true;
            }
            "version" => {
                manifest.version = parse_string(value, line_number)?;
                validate_version(&manifest.version)
                    .map_err(|message| Error::new(line_number, message))?;
                saw_version = true;
            }
            "role" => manifest.role = parse_string(value, line_number)?,
            "optional" => manifest.optional = parse_bool(value, line_number)?,
            "fs_read" => manifest.fs_read = parse_string_array(value, line_number)?,
            "fs_read_optional" => {
                manifest.fs_read_optional = parse_string_array(value, line_number)?
            }
            "fs_write" => manifest.fs_write = parse_string_array(value, line_number)?,
            "fs_write_optional" => {
                manifest.fs_write_optional = parse_string_array(value, line_number)?
            }
            "net" => manifest.net = parse_bool(value, line_number)?,
            "net_remote" => {
                manifest.net_remote = parse_net_rules(value, line_number)?;
                manifest.net = true;
            }
            "net_remote_optional" => {
                manifest.net_remote_optional = parse_net_rules(value, line_number)?;
                manifest.net = true;
            }
            "net_listen" => {
                manifest.net_listen = parse_net_ports(value, line_number)?;
                manifest.net = true;
            }
            "net_listen_optional" => {
                manifest.net_listen_optional = parse_net_ports(value, line_number)?;
                manifest.net = true;
            }
            "spawn" => manifest.spawn = parse_bool(value, line_number)?,
            "spawn_programs" => {
                manifest.spawn_programs = parse_string_array(value, line_number)?;
                manifest.spawn = true;
            }
            "spawn_programs_optional" => {
                manifest.spawn_programs_optional = parse_string_array(value, line_number)?;
                manifest.spawn = true;
            }
            "trace" => manifest.trace = parse_bool(value, line_number)?,
            "trace_optional" => {
                manifest.trace_optional = parse_bool(value, line_number)?;
                manifest.trace |= manifest.trace_optional;
            }
            "args" => manifest.args = parse_string_array(value, line_number)?,
            _ => unreachable!("canonical_key only returns known keys"),
        }
    }

    if !saw_name {
        return Err(Error::new(0, "missing required key `name`"));
    }
    if !saw_version {
        return Err(Error::new(0, "missing required key `version`"));
    }
    Ok(manifest)
}

/// Map an exact key spelling to its canonical form.
fn canonical_key(key: &str) -> Option<&'static str> {
    match key.trim() {
        "name" => Some("name"),
        "version" => Some("version"),
        "role" => Some("role"),
        "optional" => Some("optional"),
        "fs_read" | "fs.read" => Some("fs_read"),
        "fs_write" | "fs.write" => Some("fs_write"),
        "fs_read.optional" | "fs.read.optional" => Some("fs_read_optional"),
        "fs_write.optional" | "fs.write.optional" => Some("fs_write_optional"),
        "net" => Some("net"),
        "net.remote" => Some("net_remote"),
        "net.remote.optional" => Some("net_remote_optional"),
        "net.listen" => Some("net_listen"),
        "net.listen.optional" => Some("net_listen_optional"),
        "spawn" => Some("spawn"),
        "spawn.programs" => Some("spawn_programs"),
        "spawn.programs.optional" => Some("spawn_programs_optional"),
        "trace" => Some("trace"),
        "trace.optional" => Some("trace_optional"),
        "args" => Some("args"),
        _ => None,
    }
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

/// Split `key = value` at the first `=` outside a string.
fn split_assignment(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut in_string = false;
    let mut escaped = false;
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
        } else if *byte == b'=' {
            let key = line[..index].trim();
            let value = line[index + 1..].trim();
            if key.is_empty() || value.is_empty() {
                return None;
            }
            return Some((key, value));
        }
    }
    None
}

/// Parse one quoted string with the supported escapes.
fn parse_string(value: &str, line: usize) -> Result<String, Error> {
    let bytes = value.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return Err(Error::new(line, "expected a double-quoted string"));
    }
    let inner = &value[1..value.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        let Some(escaped) = chars.next() else {
            return Err(Error::new(line, "trailing backslash in string"));
        };
        match escaped {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            other => return Err(Error::new(line, format!("unsupported escape `\\{other}`"))),
        }
    }
    Ok(out)
}

/// Parse `true` or `false`.
fn parse_bool(value: &str, line: usize) -> Result<bool, Error> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(Error::new(line, "expected `true` or `false`")),
    }
}

/// Parse a single-line array of quoted strings.
fn parse_string_array(value: &str, line: usize) -> Result<Vec<String>, Error> {
    let value = value.trim();
    if !value.starts_with('[') || !value.ends_with(']') {
        return Err(Error::new(line, "expected `[ ... ]` array"));
    }
    let inner = &value[1..value.len() - 1];
    let mut strings = Vec::new();
    let mut cursor = 0usize;
    loop {
        cursor = skip_whitespace(inner, cursor);
        if cursor >= inner.len() {
            break;
        }
        let Some(end) = scan_string(inner, cursor) else {
            return Err(Error::new(line, "expected a quoted array element"));
        };
        strings.push(parse_string(&inner[cursor..end], line)?);
        cursor = skip_whitespace(inner, end);
        if cursor < inner.len() {
            if inner.as_bytes()[cursor] != b',' {
                return Err(Error::new(line, "expected `,` between array elements"));
            }
            cursor += 1;
        }
    }
    Ok(strings)
}

/// Parse a `CIDR:port` string array.
fn parse_net_rules(value: &str, line: usize) -> Result<Vec<NetRule>, Error> {
    let strings = parse_string_array(value, line)?;
    let mut rules = Vec::with_capacity(strings.len());
    for text in strings {
        let rule = NetRule::parse(&text)
            .ok_or_else(|| Error::new(line, format!("invalid network rule `{text}`")))?;
        rules.push(rule);
    }
    Ok(rules)
}

/// Parse a string array of decimal TCP ports.
fn parse_net_ports(value: &str, line: usize) -> Result<Vec<u16>, Error> {
    let strings = parse_string_array(value, line)?;
    let mut ports = Vec::with_capacity(strings.len());
    for text in strings {
        let port = text
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| Error::new(line, format!("invalid port `{text}`")))?;
        ports.push(port);
    }
    Ok(ports)
}

/// Skip spaces and tabs.
fn skip_whitespace(text: &str, mut cursor: usize) -> usize {
    let bytes = text.as_bytes();
    while cursor < bytes.len() && (bytes[cursor] == b' ' || bytes[cursor] == b'\t') {
        cursor += 1;
    }
    cursor
}

/// Return the end (exclusive) of the quoted string starting at `cursor`.
fn scan_string(text: &str, cursor: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if cursor >= bytes.len() || bytes[cursor] != b'"' {
        return None;
    }
    let mut index = cursor + 1;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            return Some(index + 1);
        }
        index += 1;
    }
    None
}

/// Require `digits.digits.digits`.
fn validate_version(version: &str) -> Result<(), String> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3 {
        return Err(String::from("version must be `major.minor.patch`"));
    }
    for part in parts {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(String::from("version components must be decimal numbers"));
        }
    }
    Ok(())
}

/// One policy rule: the maximum capabilities for a role.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rule {
    /// Allowed read path prefixes.
    pub read: Vec<String>,
    /// Allowed write path prefixes.
    pub write: Vec<String>,
    /// Whether any network capability may be granted (coarse gate).
    pub net: bool,
    /// Remote endpoints the role may connect to. Empty with `net = true`
    /// preserves the legacy "any remote" rule.
    pub net_remote: Vec<NetRule>,
    /// Listen ports the role may bind. Empty with `net = true` preserves the
    /// legacy "any port" rule.
    pub net_listen: Vec<u16>,
    /// Whether spawn capability may be granted (coarse gate).
    pub spawn: bool,
    /// Programs the role may spawn. Empty with `spawn = true` preserves the
    /// legacy "any program" rule.
    pub spawn_programs: Vec<String>,
    /// Whether tracing may be granted.
    pub trace: bool,
}

/// `/etc/policy.toml`: defaults plus named roles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// Rule for roles without a section.
    pub default: Rule,
    /// Per-role rules.
    pub roles: BTreeMap<String, Rule>,
}

impl Policy {
    /// The rule that applies to `role`.
    pub fn rule(&self, role: &str) -> &Rule {
        self.roles.get(role).unwrap_or(&self.default)
    }
}

/// Parse `/etc/policy.toml`.
pub fn parse_policy(text: &str) -> Result<Policy, Error> {
    let mut policy = Policy::default();
    let mut role: Option<String> = None;
    let mut seen_top: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut seen_role: BTreeMap<&'static str, usize> = BTreeMap::new();

    for (index, raw) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if !line.ends_with(']') {
                return Err(Error::new(line_number, "unterminated table header"));
            }
            let name = line[1..line.len() - 1].trim();
            let Some(rest) = name.strip_prefix("role.") else {
                return Err(Error::new(
                    line_number,
                    "only `[role.<name>]` tables are supported",
                ));
            };
            if rest.is_empty() || !valid_role_name(rest) {
                return Err(Error::new(line_number, "invalid role name"));
            }
            if policy.roles.contains_key(rest) {
                return Err(Error::new(line_number, "duplicate role section"));
            }
            policy.roles.insert(String::from(rest), Rule::default());
            role = Some(String::from(rest));
            seen_role.clear();
            continue;
        }
        let (key, value) = split_assignment(line)
            .ok_or_else(|| Error::new(line_number, "expected `key = value`"))?;
        let key = key.trim();
        match &role {
            None => {
                let canonical = match key {
                    "default_read" => "default_read",
                    "default_write" => "default_write",
                    "default_net" => "default_net",
                    "default_net_remote" => "default_net_remote",
                    "default_net_listen" => "default_net_listen",
                    "default_spawn" => "default_spawn",
                    "default_spawn_programs" => "default_spawn_programs",
                    "default_trace" => "default_trace",
                    _ => {
                        return Err(Error::new(
                            line_number,
                            format!("unknown policy key `{key}`"),
                        ))
                    }
                };
                if let Some(previous) = seen_top.insert(canonical, line_number) {
                    return Err(Error::new(
                        line_number,
                        format!("duplicate key `{key}` (first on line {previous})"),
                    ));
                }
                match canonical {
                    "default_read" => policy.default.read = parse_string_array(value, line_number)?,
                    "default_write" => {
                        policy.default.write = parse_string_array(value, line_number)?
                    }
                    "default_net" => policy.default.net = parse_bool(value, line_number)?,
                    "default_net_remote" => {
                        policy.default.net_remote = parse_net_rules(value, line_number)?
                    }
                    "default_net_listen" => {
                        policy.default.net_listen = parse_net_ports(value, line_number)?
                    }
                    "default_spawn" => policy.default.spawn = parse_bool(value, line_number)?,
                    "default_spawn_programs" => {
                        policy.default.spawn_programs = parse_string_array(value, line_number)?
                    }
                    "default_trace" => policy.default.trace = parse_bool(value, line_number)?,
                    _ => unreachable!(),
                }
            }
            Some(name) => {
                let canonical = match key {
                    "read" => "read",
                    "write" => "write",
                    "net" => "net",
                    "net_remote" => "net_remote",
                    "net_listen" => "net_listen",
                    "spawn" => "spawn",
                    "spawn_programs" => "spawn_programs",
                    "trace" => "trace",
                    _ => return Err(Error::new(line_number, format!("unknown role key `{key}`"))),
                };
                if let Some(previous) = seen_role.insert(canonical, line_number) {
                    return Err(Error::new(
                        line_number,
                        format!("duplicate key `{key}` (first on line {previous})"),
                    ));
                }
                let rule = policy
                    .roles
                    .get_mut(name)
                    .expect("the role section was inserted above");
                match canonical {
                    "read" => rule.read = parse_string_array(value, line_number)?,
                    "write" => rule.write = parse_string_array(value, line_number)?,
                    "net" => rule.net = parse_bool(value, line_number)?,
                    "net_remote" => rule.net_remote = parse_net_rules(value, line_number)?,
                    "net_listen" => rule.net_listen = parse_net_ports(value, line_number)?,
                    "spawn" => rule.spawn = parse_bool(value, line_number)?,
                    "spawn_programs" => {
                        rule.spawn_programs = parse_string_array(value, line_number)?
                    }
                    "trace" => rule.trace = parse_bool(value, line_number)?,
                    _ => unreachable!(),
                }
            }
        }
    }
    Ok(policy)
}

/// Role names are ASCII letters, digits, `_`, and `-`.
fn valid_role_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Why a requested capability was denied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Denial {
    /// Capability name (`read`, `write`, `net`, `spawn`, `trace`).
    pub capability: String,
    /// Requested value (a path or `true`).
    pub requested: String,
}

impl fmt::Display for Denial {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}={}", self.capability, self.requested)
    }
}

/// The capabilities an application is allowed to hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grant {
    /// Granted read path prefixes.
    pub fs_read: Vec<String>,
    /// Granted write path prefixes.
    pub fs_write: Vec<String>,
    /// Whether a network capability is granted.
    pub net: bool,
    /// Granted remote endpoints.
    pub net_remote: Vec<NetRule>,
    /// Granted listen ports.
    pub net_listen: Vec<u16>,
    /// Whether spawning is granted.
    pub spawn: bool,
    /// Granted program paths.
    pub spawn_programs: Vec<String>,
    /// Whether tracing is granted.
    pub trace: bool,
}

/// The result of applying policy to a manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Everything requested was granted.
    Granted(Grant),
    /// The app may start with the reduced set (`optional = true`).
    Reduced {
        /// The reduced capability set.
        grant: Grant,
        /// The requested capabilities that were denied.
        denials: Vec<Denial>,
    },
    /// The app must not start.
    Refused {
        /// The requested capabilities that were denied.
        denials: Vec<Denial>,
    },
}

/// Compute `granted = requested AND policy`.
///
/// Required grants that are denied refuse the launch unless the manifest is
/// `optional`. Optional grants that are denied are simply left out; the app
/// still starts and every denial is returned for the launcher to log.
pub fn attenuate(manifest: &Manifest, policy: &Policy) -> Decision {
    let rule = policy.rule(&manifest.role);
    let mut denials = Vec::new();
    let mut required_denied = false;
    let mut grant = Grant::default();

    required_denied |= attenuate_paths(
        &manifest.fs_read,
        &rule.read,
        false,
        "read",
        &mut grant.fs_read,
        &mut denials,
    );
    required_denied |= attenuate_paths(
        &manifest.fs_read_optional,
        &rule.read,
        true,
        "read",
        &mut grant.fs_read,
        &mut denials,
    );
    required_denied |= attenuate_paths(
        &manifest.fs_write,
        &rule.write,
        false,
        "write",
        &mut grant.fs_write,
        &mut denials,
    );
    required_denied |= attenuate_paths(
        &manifest.fs_write_optional,
        &rule.write,
        true,
        "write",
        &mut grant.fs_write,
        &mut denials,
    );

    for (rules, optional) in [
        (&manifest.net_remote, false),
        (&manifest.net_remote_optional, true),
    ] {
        for requested in rules {
            if rule.net
                && (rule.net_remote.is_empty()
                    || rule
                        .net_remote
                        .iter()
                        .any(|allowed| requested.contained_by(*allowed)))
            {
                grant.net_remote.push(*requested);
            } else {
                denials.push(Denial {
                    capability: String::from("net.remote"),
                    requested: net_rule_text(requested),
                });
                required_denied |= !optional;
            }
        }
    }
    for (ports, optional) in [
        (&manifest.net_listen, false),
        (&manifest.net_listen_optional, true),
    ] {
        for port in ports {
            if rule.net && (rule.net_listen.is_empty() || rule.net_listen.contains(port)) {
                grant.net_listen.push(*port);
            } else {
                denials.push(Denial {
                    capability: String::from("net.listen"),
                    requested: port.to_string(),
                });
                required_denied |= !optional;
            }
        }
    }
    if manifest.net {
        if rule.net {
            grant.net = true;
        } else {
            denials.push(Denial {
                capability: String::from("net"),
                requested: String::from("true"),
            });
            required_denied = true;
        }
    }

    for (programs, optional) in [
        (&manifest.spawn_programs, false),
        (&manifest.spawn_programs_optional, true),
    ] {
        for program in programs {
            if rule.spawn
                && (rule.spawn_programs.is_empty()
                    || rule
                        .spawn_programs
                        .iter()
                        .any(|allowed| program_allowed(allowed, program)))
            {
                grant.spawn_programs.push(program.clone());
            } else {
                denials.push(Denial {
                    capability: String::from("spawn.program"),
                    requested: program.clone(),
                });
                required_denied |= !optional;
            }
        }
    }
    if manifest.spawn {
        if rule.spawn {
            grant.spawn = true;
        } else {
            denials.push(Denial {
                capability: String::from("spawn"),
                requested: String::from("true"),
            });
            required_denied = true;
        }
    }

    if manifest.trace && rule.trace {
        grant.trace = true;
    } else if manifest.trace {
        denials.push(Denial {
            capability: String::from("trace"),
            requested: String::from("true"),
        });
        required_denied = true;
    }
    if manifest.trace_optional {
        if rule.trace {
            grant.trace = true;
        } else {
            denials.push(Denial {
                capability: String::from("trace"),
                requested: String::from("true"),
            });
        }
    }

    if required_denied && !manifest.optional {
        Decision::Refused { denials }
    } else if denials.is_empty() {
        Decision::Granted(grant)
    } else {
        Decision::Reduced { grant, denials }
    }
}

/// Attenuate one path list, returning whether a required path was denied.
fn attenuate_paths(
    requested: &[String],
    policy: &[String],
    optional: bool,
    capability: &str,
    grant: &mut Vec<String>,
    denials: &mut Vec<Denial>,
) -> bool {
    let mut required_denied = false;
    for path in requested {
        if allowed(path, policy) {
            grant.push(path.clone());
        } else {
            denials.push(Denial {
                capability: String::from(capability),
                requested: path.clone(),
            });
            required_denied |= !optional;
        }
    }
    required_denied
}

/// Whether `requested` is at or below one of the allowed prefixes.
fn allowed(requested: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|prefix| path_prefix(prefix, requested))
}

/// A program allowlist entry either names one path or a directory prefix
/// ending in `/`.
fn program_allowed(allowed: &str, requested: &str) -> bool {
    let allowed = allowed.strip_prefix('/').unwrap_or(allowed);
    let requested = requested.strip_prefix('/').unwrap_or(requested);
    if allowed.ends_with('/') {
        requested.starts_with(allowed)
    } else {
        allowed == requested
    }
}

/// Format a rule for a denial record.
fn net_rule_text(rule: &NetRule) -> String {
    let bytes = rule.cidr.network.bytes();
    format!(
        "{}.{}.{}.{}/{}:{}",
        bytes[0], bytes[1], bytes[2], bytes[3], rule.cidr.prefix, rule.port
    )
}

/// Component-aware prefix test: `/etc` allows `/etc` and `/etc/x`, not `/etcx`.
///
/// `..` components are rejected outright. Before this check, a manifest could
/// request `/etc/../secret` and satisfy a prefix test for `/etc`; if the VFS
/// then resolved `..`, the policy would be bypassed.
fn path_prefix(prefix: &str, path: &str) -> bool {
    if path.split('/').any(|component| component == "..") {
        return false;
    }
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return path.starts_with('/');
    }
    if path == prefix {
        return true;
    }
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use proptest::prop_assert;

    const VALID: &str = r#"
# hello service
name = "hello"
version = "1.2.3"
role = "user"
optional = false
fs_read = ["/etc", "/bin"]
fs_write = ["/tmp"]
net = false
spawn = true
trace = false
args = ["--quiet", "a b"]
"#;

    #[test]
    fn parses_a_full_manifest() {
        let manifest = parse_manifest(VALID).expect("valid manifest");
        assert_eq!(manifest.name, "hello");
        assert_eq!(manifest.version, "1.2.3");
        assert_eq!(manifest.role, "user");
        assert!(!manifest.optional);
        assert_eq!(manifest.fs_read, vec!["/etc", "/bin"]);
        assert_eq!(manifest.fs_write, vec!["/tmp"]);
        assert!(!manifest.net);
        assert!(manifest.spawn);
        assert!(!manifest.trace);
        assert_eq!(manifest.args, vec!["--quiet", "a b"]);
    }

    #[test]
    fn comments_inside_strings_are_not_comments() {
        let text = "name = \"a#b\"\nversion = \"0.0.1\" # trailing\n";
        let manifest = parse_manifest(text).expect("valid");
        assert_eq!(manifest.name, "a#b");
    }

    #[test]
    fn escapes_are_decoded() {
        let text = "name = \"a\\\"b\\\\c\\n\"\nversion = \"0.0.1\"\n";
        let manifest = parse_manifest(text).expect("valid");
        assert_eq!(manifest.name, "a\"b\\c\n");
    }

    #[test]
    fn missing_required_keys_are_errors() {
        assert!(parse_manifest("version = \"0.0.1\"\n").is_err());
        assert!(parse_manifest("name = \"x\"\n").is_err());
        assert!(parse_manifest("name = \"x\"\nversion = \"1.0\"\n").is_err());
    }

    #[test]
    fn duplicate_keys_are_errors() {
        let text = "name = \"x\"\nname = \"y\"\nversion = \"0.0.1\"\n";
        assert!(parse_manifest(text).is_err());
    }

    #[test]
    fn unknown_keys_are_errors() {
        let text = "name = \"x\"\nversion = \"0.0.1\"\nroot = true\n";
        assert!(parse_manifest(text).is_err());
    }

    #[test]
    fn policy_parses_roles_and_defaults() {
        let text = r#"
default_read = ["/public"]
default_write = []
default_net = false
default_spawn = false
default_trace = false

[role.shell]
read = ["/", "/etc"]
write = ["/tmp"]
net = false
spawn = true
trace = false
"#;
        let policy = parse_policy(text).expect("policy");
        assert_eq!(policy.default.read, vec!["/public"]);
        assert_eq!(policy.rule("shell").read, vec!["/", "/etc"]);
        assert!(policy.rule("shell").spawn);
        assert!(!policy.rule("missing").spawn);
    }

    #[test]
    fn policy_rejects_unknown_keys_and_bad_tables() {
        assert!(parse_policy("nope = []\n").is_err());
        assert!(parse_policy("[other]\nread = []\n").is_err());
        assert!(parse_policy("[role.]\nread = []\n").is_err());
    }

    #[test]
    fn path_prefix_is_component_aware() {
        assert!(path_prefix("/etc", "/etc"));
        assert!(path_prefix("/etc", "/etc/passwd"));
        assert!(!path_prefix("/etc", "/etcetera"));
        assert!(path_prefix("/", "/anything"));
        assert!(!path_prefix("/etc/", "/et"));
    }

    #[test]
    fn attenuation_refuses_over_request() {
        let manifest = Manifest {
            name: String::from("evil"),
            version: String::from("1.0.0"),
            role: String::from("user"),
            optional: false,
            fs_read: vec![String::from("/secret")],
            fs_write: vec![String::from("/")],
            net: true,
            spawn: true,
            trace: true,
            args: Vec::new(),
            ..Manifest::default()
        };
        let policy = Policy {
            default: Rule {
                read: vec![String::from("/etc")],
                write: Vec::new(),
                net: false,
                spawn: false,
                trace: false,
                ..Rule::default()
            },
            roles: BTreeMap::new(),
        };
        match attenuate(&manifest, &policy) {
            Decision::Refused { denials } => {
                assert_eq!(denials.len(), 5);
                assert!(denials.iter().any(|denial| denial.capability == "read"));
                assert!(denials.iter().any(|denial| denial.capability == "trace"));
            }
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    #[test]
    fn optional_apps_receive_a_reduced_grant() {
        let manifest = Manifest {
            name: String::from("partial"),
            version: String::from("1.0.0"),
            role: String::from("user"),
            optional: true,
            fs_read: vec![String::from("/etc"), String::from("/secret")],
            fs_write: Vec::new(),
            net: false,
            spawn: true,
            trace: false,
            args: Vec::new(),
            ..Manifest::default()
        };
        let policy = Policy {
            default: Rule {
                read: vec![String::from("/etc")],
                write: Vec::new(),
                net: true,
                spawn: false,
                trace: true,
                ..Rule::default()
            },
            roles: BTreeMap::new(),
        };
        match attenuate(&manifest, &policy) {
            Decision::Reduced { grant, denials } => {
                assert_eq!(grant.fs_read, vec!["/etc"]);
                assert!(!grant.net);
                assert!(!grant.spawn);
                assert_eq!(denials.len(), 2);
            }
            other => panic!("expected a reduced grant, got {other:?}"),
        }
    }

    #[test]
    fn manifest_cannot_escalate_through_path_traversal_or_extra_rights() {
        let policy = Policy {
            default: Rule {
                read: vec![String::from("/etc")],
                write: Vec::new(),
                net: false,
                spawn: false,
                trace: false,
                ..Rule::default()
            },
            roles: BTreeMap::new(),
        };
        let manifest = Manifest {
            name: String::from("escalate"),
            version: String::from("1.0.0"),
            role: String::from("user"),
            optional: false,
            fs_read: vec![
                String::from("/etc/../secret"),
                String::from("/etcx"),
                String::from("/etc/passwd"),
            ],
            fs_write: vec![String::from("/etc/shadow")],
            net: true,
            spawn: true,
            trace: true,
            args: Vec::new(),
            ..Manifest::default()
        };
        match attenuate(&manifest, &policy) {
            Decision::Refused { denials } => {
                // Traversal, the sibling-prefix path, and every extra right
                // are denied; only /etc/passwd is granted.
                assert_eq!(
                    denials
                        .iter()
                        .filter(|denial| denial.capability == "read")
                        .count(),
                    2
                );
                assert!(denials
                    .iter()
                    .any(|denial| denial.requested == "/etc/../secret"));
                assert!(denials.iter().any(|denial| denial.capability == "net"));
                assert!(denials.iter().any(|denial| denial.capability == "spawn"));
                assert!(denials.iter().any(|denial| denial.capability == "write"));
            }
            other => panic!("escalating manifest was accepted: {other:?}"),
        }
    }

    #[test]
    fn full_grant_when_policy_allows_everything() {
        let manifest = parse_manifest(VALID).expect("manifest");
        let policy = parse_policy(
            "default_read = [\"/\"]\ndefault_write = [\"/tmp\"]\ndefault_spawn = true\n",
        )
        .expect("policy");
        match attenuate(&manifest, &policy) {
            Decision::Granted(grant) => {
                assert_eq!(grant.fs_read, vec!["/etc", "/bin"]);
                assert!(grant.spawn);
            }
            other => panic!("expected a grant, got {other:?}"),
        }
    }

    #[test]
    fn parses_v2_dotted_grants_and_per_grant_optional_lists() {
        let text = r#"
name = "alice-app"
version = "1.0.0"
role = "user"
fs.read = ["/home/alice"]
fs.write.optional = ["/tmp/alice"]
net.remote = ["10.0.2.2:80"]
net.listen.optional = ["8080"]
spawn.programs = ["/bin/echo"]
trace.optional = true
"#;
        let manifest = parse_manifest(text).expect("v2 manifest");
        assert_eq!(manifest.fs_read, vec!["/home/alice"]);
        assert_eq!(manifest.fs_write_optional, vec!["/tmp/alice"]);
        assert!(manifest.net);
        assert_eq!(manifest.net_remote.len(), 1);
        assert_eq!(manifest.net_listen_optional, vec![8080]);
        assert!(manifest.spawn);
        assert_eq!(manifest.spawn_programs, vec!["/bin/echo"]);
        assert!(manifest.trace_optional);
    }

    #[test]
    fn read_grants_are_confined_to_the_requested_subtree() {
        let manifest =
            parse_manifest("name = \"a\"\nversion = \"1.0.0\"\nfs.read = [\"/home/alice\"]\n")
                .expect("manifest");
        let policy = parse_policy(
            "default_read = [\"/\", \"/etc\"]\ndefault_write = []\ndefault_net = false\n\
             default_spawn = false\ndefault_trace = false\n",
        )
        .expect("policy");
        // The policy is broader than the request, so the request is granted.
        match attenuate(&manifest, &policy) {
            Decision::Granted(grant) => assert_eq!(grant.fs_read, vec!["/home/alice"]),
            other => panic!("expected grant, got {other:?}"),
        }

        // A requested sibling or /etc/secret is denied by a policy that only
        // allows /home/alice.
        let manifest = parse_manifest(
            "name = \"b\"\nversion = \"1.0.0\"\n\
             fs.read = [\"/home/alice\", \"/home/bob\", \"/etc/secret\"]\n",
        )
        .expect("manifest");
        let policy = parse_policy(
            "default_read = [\"/home/alice\"]\ndefault_write = []\ndefault_net = false\n\
             default_spawn = false\ndefault_trace = false\n",
        )
        .expect("policy");
        match attenuate(&manifest, &policy) {
            Decision::Refused { denials } => {
                assert_eq!(denials.len(), 2);
                assert!(denials.iter().all(|denial| denial.capability == "read"));
            }
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    #[test]
    fn net_rules_and_spawn_programs_are_intersected_with_policy() {
        let manifest = parse_manifest(
            "name = \"n\"\nversion = \"1.0.0\"\n\
             net.remote = [\"10.0.2.2:80\", \"10.0.3.0/24:80\", \"10.0.2.2:81\"]\n\
             net.listen = [\"8080\"]\n\
             spawn.programs = [\"bin/echo\", \"bin/cat\"]\n",
        )
        .expect("manifest");
        let policy = parse_policy(
            "default_read = []\ndefault_write = []\ndefault_net = true\n\
             default_net_remote = [\"10.0.2.0/24:80\"]\n\
             default_net_listen = [\"8080\"]\ndefault_spawn = true\n\
             default_spawn_programs = [\"bin/echo\"]\n",
        )
        .expect("policy");
        match attenuate(&manifest, &policy) {
            Decision::Refused { denials } => {
                assert_eq!(denials.len(), 3);
                assert!(denials
                    .iter()
                    .any(|denial| denial.capability == "net.remote"));
                assert!(denials
                    .iter()
                    .any(|denial| denial.capability == "spawn.program"));
            }
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_text_never_panics(text in ".{0,512}") {
            let _ = parse_manifest(&text);
            let _ = parse_policy(&text);
        }

        #[test]
        fn granted_paths_are_a_subset_of_requested(
            read in proptest::collection::vec("[a-z/]{1,16}", 0..6),
            policy_read in proptest::collection::vec("[a-z/]{1,16}", 0..6),
        ) {
            let manifest = Manifest {
                name: String::from("p"),
                version: String::from("1.0.0"),
                role: String::from("user"),
                optional: true,
                fs_read: read.clone(),
                ..Manifest::default()
            };
            let policy = Policy {
                default: Rule {
                    read: policy_read,
                    ..Rule::default()
                },
                roles: BTreeMap::new(),
            };
            if let Decision::Granted(grant) | Decision::Reduced { grant, .. } =
                attenuate(&manifest, &policy)
            {
                for path in &grant.fs_read {
                    prop_assert!(read.contains(path));
                }
            }
        }
    }
}
