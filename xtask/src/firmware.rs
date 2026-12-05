//! Portable UEFI/OVMF firmware discovery.
//!
//! QEMU installations do not agree on where OVMF lives. Debian and Ubuntu ship
//! several sizes under `/usr/share/OVMF`, Fedora uses `/usr/share/edk2`, and
//! Arch keeps the 4 MiB pair in `/usr/share/edk2/x64`. Hard-coding one filename
//! is therefore not portable (GitHub's Ubuntu image ships `OVMF_CODE_4M.fd`
//! while Arch ships `OVMF_CODE.4m.fd`).
//!
//! Discovery order:
//! 1. `CENTAUR_OVMF_CODE` + `CENTAUR_OVMF_VARS` overrides.
//! 2. QEMU firmware descriptors (`*.json`) from `$XDG_CONFIG_HOME`,
//!    `/etc/qemu/firmware`, and `/usr/share/qemu/firmware`.
//! 3. Fixed same-size filename pairs under the common OVMF directories.
//!
//! The descriptor parser is hand-written because `xtask` deliberately has no
//! third-party dependencies (ADR-0004). Only the subset of JSON that QEMU's
//! firmware-descriptor schema uses is supported: objects, arrays, strings,
//! numbers, booleans, and null.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// A resolvable code/vars pair plus the formats declared by its source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Firmware {
    /// UEFI code image (`OVMF_CODE*.fd`).
    pub code: PathBuf,
    /// Variable-store template (`OVMF_VARS*.fd`).
    pub vars: PathBuf,
    /// QEMU `format=` value for the code image.
    pub code_format: String,
    /// QEMU `format=` value for the variable store.
    pub vars_format: String,
}

/// One candidate that was considered, accepted or rejected.
#[derive(Clone, Debug)]
pub struct Probe {
    /// Human-readable candidate name (descriptor path or filename pair).
    pub label: String,
    /// `Some(firmware)` when the candidate was chosen, `None` when rejected.
    pub accepted: Option<Firmware>,
    /// Why the candidate was accepted or rejected.
    pub detail: String,
}

/// The outcome of a discovery pass.
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    /// The selected firmware, if any.
    pub firmware: Option<Firmware>,
    /// Where the selected firmware came from.
    pub origin: String,
    /// Every candidate considered, in the order it was considered.
    pub candidates: Vec<Probe>,
    /// A hard error (for example a half-specified override).
    pub error: Option<String>,
}

impl Discovery {
    /// A multi-line error that lists every rejected candidate.
    pub fn failure_message(&self) -> String {
        if let Some(error) = &self.error {
            return error.clone();
        }
        let mut message = String::from("no bootable UEFI firmware found");
        for candidate in &self.candidates {
            message.push_str(&format!("\n  {}: {}", candidate.label, candidate.detail));
        }
        message
    }
}

/// One `targets[]` entry from a firmware descriptor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Target {
    /// `x86_64`, `aarch64`, ...
    pub architecture: String,
    /// Machine patterns such as `pc-q35-*`.
    pub machines: Vec<String>,
}

/// One `mapping.executable` or `mapping.nvram-template` entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MappingFile {
    /// Absolute filename, if present.
    pub filename: Option<String>,
    /// `raw`, `qcow2`, ...
    pub format: Option<String>,
}

/// A parsed QEMU firmware descriptor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Descriptor {
    /// Free-text description.
    pub description: String,
    /// `interface-types` (`uefi`, `bios`, ...).
    pub interface_types: Vec<String>,
    /// Feature tags (`secure-boot`, `enrolled-keys`, ...).
    pub features: Vec<String>,
    /// Supported architecture/machine combinations.
    pub targets: Vec<Target>,
    /// UEFI code image.
    pub executable: MappingFile,
    /// Variable-store template.
    pub nvram_template: Option<MappingFile>,
}

/// Directories that may contain QEMU firmware descriptors, in priority order.
fn descriptor_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(config) = env::var_os("XDG_CONFIG_HOME") {
        dirs.push(PathBuf::from(config).join("qemu/firmware"));
    } else if let Some(home) = env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".config/qemu/firmware"));
    }
    dirs.push(PathBuf::from("/etc/qemu/firmware"));
    dirs.push(PathBuf::from("/usr/share/qemu/firmware"));
    dirs
}

/// Common OVMF directories used when no descriptor is usable.
const OVMF_DIRS: &[&str] = &[
    "/usr/share/OVMF",
    "/usr/share/ovmf",
    "/usr/share/edk2/x64",
    "/usr/share/edk2-ovmf",
    "/usr/share/qemu",
];

/// Same-family filename pairs, largest first. Never mix 4 MiB code with
/// 2 MiB vars: the variable store must match the code image.
const OVMF_PAIRS: &[(&str, &str)] = &[
    ("OVMF_CODE_4M.fd", "OVMF_VARS_4M.fd"),
    ("OVMF_CODE.4m.fd", "OVMF_VARS.4m.fd"),
    ("OVMF_CODE.fd", "OVMF_VARS.fd"),
];

/// Discover a usable UEFI firmware pair.
pub fn discover() -> Discovery {
    let mut discovery = Discovery::default();

    let code_override = env::var_os("CENTAUR_OVMF_CODE");
    let vars_override = env::var_os("CENTAUR_OVMF_VARS");
    if code_override.is_some() || vars_override.is_some() {
        let label = "CENTAUR_OVMF_CODE/CENTAUR_OVMF_VARS".to_string();
        match (code_override, vars_override) {
            (Some(code), Some(vars)) => {
                let firmware = Firmware {
                    code: PathBuf::from(code),
                    vars: PathBuf::from(vars),
                    code_format: "raw".to_string(),
                    vars_format: "raw".to_string(),
                };
                let detail = if firmware.code.is_file() && firmware.vars.is_file() {
                    let detail = "override accepted".to_string();
                    discovery.firmware = Some(firmware.clone());
                    discovery.origin = label.clone();
                    detail
                } else {
                    let detail = format!(
                        "override rejected: code {} or vars {} does not exist",
                        firmware.code.display(),
                        firmware.vars.display()
                    );
                    discovery.error = Some(detail.clone());
                    detail
                };
                discovery.candidates.push(Probe {
                    label,
                    accepted: discovery.firmware.clone(),
                    detail,
                });
            }
            _ => {
                let detail = "override rejected: set both CENTAUR_OVMF_CODE and \
                              CENTAUR_OVMF_VARS, or neither"
                    .to_string();
                discovery.error = Some(detail.clone());
                discovery.candidates.push(Probe {
                    label,
                    accepted: None,
                    detail,
                });
            }
        }
        return discovery;
    }

    for dir in descriptor_dirs() {
        if !dir.is_dir() {
            continue;
        }
        let mut entries: Vec<PathBuf> = match fs::read_dir(&dir) {
            Ok(entries) => entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
                .collect(),
            Err(error) => {
                discovery.candidates.push(Probe {
                    label: dir.display().to_string(),
                    accepted: None,
                    detail: format!("descriptor directory unreadable: {error}"),
                });
                continue;
            }
        };
        entries.sort();
        for path in entries {
            let label = path.display().to_string();
            match load_descriptor(&path) {
                Ok(descriptor) => match select_firmware(&descriptor) {
                    Ok((firmware, reason)) => {
                        discovery.candidates.push(Probe {
                            label,
                            accepted: Some(firmware.clone()),
                            detail: reason,
                        });
                        if discovery.firmware.is_none() {
                            discovery.firmware = Some(firmware);
                            discovery.origin = path.display().to_string();
                        }
                    }
                    Err(reason) => discovery.candidates.push(Probe {
                        label,
                        accepted: None,
                        detail: reason,
                    }),
                },
                Err(error) => discovery.candidates.push(Probe {
                    label,
                    accepted: None,
                    detail: format!("descriptor rejected: {error}"),
                }),
            }
        }
    }

    if discovery.firmware.is_none() {
        for dir in OVMF_DIRS {
            probe_fallback_dir(Path::new(dir), &mut discovery);
        }
    }

    discovery
}

/// Probe the fixed filename pairs in one directory.
fn probe_fallback_dir(dir: &Path, discovery: &mut Discovery) {
    for (code_name, vars_name) in OVMF_PAIRS {
        let code = dir.join(code_name);
        let vars = dir.join(vars_name);
        let code_exists = code.is_file();
        let vars_exists = vars.is_file();
        if !code_exists && !vars_exists {
            continue;
        }
        let label = format!("{} + {}", code.display(), vars.display());
        if !code_exists {
            discovery.candidates.push(Probe {
                label,
                accepted: None,
                detail: format!("rejected: missing code image {}", code.display()),
            });
            continue;
        }
        if !vars_exists {
            discovery.candidates.push(Probe {
                label,
                accepted: None,
                detail: format!("rejected: missing variable template {}", vars.display()),
            });
            continue;
        }
        let firmware = Firmware {
            code: code.clone(),
            vars: vars.clone(),
            code_format: "raw".to_string(),
            vars_format: "raw".to_string(),
        };
        discovery.candidates.push(Probe {
            label,
            accepted: Some(firmware.clone()),
            detail: format!("accepted same-family pair ({code_name} + {vars_name})"),
        });
        if discovery.firmware.is_none() {
            discovery.firmware = Some(firmware);
            discovery.origin = dir.display().to_string();
        }
    }
}

/// Read and parse one descriptor file.
pub fn load_descriptor(path: &Path) -> Result<Descriptor, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    parse_descriptor(&text)
}

/// Parse a QEMU firmware descriptor from JSON text.
pub fn parse_descriptor(text: &str) -> Result<Descriptor, String> {
    let value = Json::parse(text)?;
    let object = value
        .as_object()
        .ok_or("descriptor root is not a JSON object")?;

    let description = object
        .get("description")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    let interface_types = string_array(object.get("interface-types"));
    let features = string_array(object.get("features"));

    let targets = match object.get("targets") {
        Some(Json::Array(items)) => {
            let mut targets = Vec::with_capacity(items.len());
            for item in items {
                let target = item.as_object().ok_or("targets[] entry is not an object")?;
                targets.push(Target {
                    architecture: target
                        .get("architecture")
                        .and_then(Json::as_str)
                        .unwrap_or("")
                        .to_string(),
                    machines: string_array(target.get("machines")),
                });
            }
            targets
        }
        Some(_) => return Err("targets is not an array".to_string()),
        None => Vec::new(),
    };

    let mapping = object
        .get("mapping")
        .and_then(Json::as_object)
        .ok_or("mapping is missing or not an object")?;
    let executable =
        parse_mapping_file(mapping.get("executable"))?.ok_or("mapping.executable is missing")?;
    let nvram_template = parse_mapping_file(mapping.get("nvram-template"))?;

    Ok(Descriptor {
        description,
        interface_types,
        features,
        targets,
        executable,
        nvram_template,
    })
}

/// Parse one mapping entry, tolerating its absence.
fn parse_mapping_file(value: Option<&Json>) -> Result<Option<MappingFile>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if matches!(value, Json::Null) {
        return Ok(None);
    }
    let object = value.as_object().ok_or("mapping entry is not an object")?;
    let filename = match object.get("filename") {
        Some(Json::String(text)) => Some(text.clone()),
        Some(Json::Null) | None => None,
        Some(_) => return Err("mapping filename is not a string".to_string()),
    };
    let format = match object.get("format") {
        Some(Json::String(text)) => Some(text.clone()),
        Some(Json::Null) | None => None,
        Some(_) => return Err("mapping format is not a string".to_string()),
    };
    Ok(Some(MappingFile { filename, format }))
}

/// Convert a JSON value into a list of strings, ignoring non-strings.
fn string_array(value: Option<&Json>) -> Vec<String> {
    match value {
        Some(Json::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// Evaluate a descriptor against CentaurOS requirements.
///
/// The `Ok` string explains the acceptance; the `Err` string is the reason the
/// candidate was rejected, in the order the checks run.
pub fn select_firmware(descriptor: &Descriptor) -> Result<(Firmware, String), String> {
    if !descriptor.interface_types.iter().any(|kind| kind == "uefi") {
        return Err("rejected: interface-types does not include `uefi`".to_string());
    }
    if !descriptor
        .targets
        .iter()
        .any(|target| target.architecture == "x86_64")
    {
        return Err("rejected: no x86_64 target".to_string());
    }
    if !descriptor
        .targets
        .iter()
        .filter(|target| target.architecture == "x86_64")
        .any(|target| target.machines.iter().any(|machine| supports_q35(machine)))
    {
        return Err("rejected: no target machine matches pc-q35-*".to_string());
    }
    for forbidden in ["secure-boot", "enrolled-keys"] {
        if descriptor
            .features
            .iter()
            .any(|feature| feature == forbidden)
        {
            return Err(format!(
                "rejected: features include `{forbidden}` (CentaurOS boots an unenrolled image)"
            ));
        }
    }

    let executable = &descriptor.executable;
    let Some(code) = executable
        .filename
        .as_deref()
        .filter(|name| !name.is_empty())
    else {
        return Err("rejected: mapping.executable.filename is missing".to_string());
    };
    let nvram = descriptor.nvram_template.as_ref().ok_or(
        "rejected: mapping.nvram-template is missing (a writable variable store is required)",
    )?;
    let Some(vars) = nvram.filename.as_deref().filter(|name| !name.is_empty()) else {
        return Err("rejected: mapping.nvram-template.filename is missing".to_string());
    };

    let code = PathBuf::from(code);
    let vars = PathBuf::from(vars);
    if !code.is_file() {
        return Err(format!(
            "rejected: code image {} does not exist",
            code.display()
        ));
    }
    if !vars.is_file() {
        return Err(format!(
            "rejected: variable template {} does not exist",
            vars.display()
        ));
    }

    let firmware = Firmware {
        code,
        vars,
        code_format: executable
            .format
            .clone()
            .unwrap_or_else(|| "raw".to_string()),
        vars_format: nvram.format.clone().unwrap_or_else(|| "raw".to_string()),
    };
    let detail = format!(
        "accepted ({}): {} + {} [{} + {}]",
        descriptor.description,
        firmware.code.display(),
        firmware.vars.display(),
        firmware.code_format,
        firmware.vars_format
    );
    Ok((firmware, detail))
}

/// Whether one descriptor machine pattern covers QEMU's q35 machine family.
fn supports_q35(pattern: &str) -> bool {
    pattern == "pc-q35" || pattern.starts_with("pc-q35-")
}

// ---------------------------------------------------------------------------
// Minimal JSON parser (no third-party dependencies).
// ---------------------------------------------------------------------------

/// The subset of JSON used by firmware descriptors.
#[derive(Clone, Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

impl Json {
    fn parse(text: &str) -> Result<Json, String> {
        let mut parser = Parser {
            bytes: text.as_bytes(),
            index: 0,
        };
        parser.skip_whitespace();
        let value = parser.value()?;
        parser.skip_whitespace();
        if parser.index != parser.bytes.len() {
            return Err(format!(
                "trailing data at byte {} after the JSON value",
                parser.index
            ));
        }
        Ok(value)
    }

    fn as_object(&self) -> Option<&BTreeMap<String, Json>> {
        match self {
            Json::Object(object) => Some(object),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(text) => Some(text),
            _ => None,
        }
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    index: usize,
}

impl Parser<'_> {
    fn skip_whitespace(&mut self) {
        while let Some(byte) = self.bytes.get(self.index) {
            if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                self.index += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.index).copied()
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        if self.peek() == Some(byte) {
            self.index += 1;
            Ok(())
        } else {
            Err(format!(
                "expected `{}` at byte {}",
                byte as char, self.index
            ))
        }
    }

    fn value(&mut self) -> Result<Json, String> {
        self.skip_whitespace();
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Json::String(self.string()?)),
            Some(b't') => {
                self.literal(b"true")?;
                Ok(Json::Bool(true))
            }
            Some(b'f') => {
                self.literal(b"false")?;
                Ok(Json::Bool(false))
            }
            Some(b'n') => {
                self.literal(b"null")?;
                Ok(Json::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(other) => Err(format!(
                "unexpected byte `{}` at byte {}",
                other as char, self.index
            )),
            None => Err("unexpected end of JSON input".to_string()),
        }
    }

    fn literal(&mut self, text: &[u8]) -> Result<(), String> {
        if self.bytes[self.index..].starts_with(text) {
            self.index += text.len();
            Ok(())
        } else {
            Err(format!("invalid literal at byte {}", self.index))
        }
    }

    fn object(&mut self) -> Result<Json, String> {
        self.expect(b'{')?;
        let mut object = BTreeMap::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.index += 1;
            return Ok(Json::Object(object));
        }
        loop {
            self.skip_whitespace();
            let key = self.string()?;
            self.skip_whitespace();
            self.expect(b':')?;
            let value = self.value()?;
            object.insert(key, value);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => {
                    self.index += 1;
                }
                Some(b'}') => {
                    self.index += 1;
                    return Ok(Json::Object(object));
                }
                _ => return Err(format!("expected `,` or `}}` at byte {}", self.index)),
            }
        }
    }

    fn array(&mut self) -> Result<Json, String> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.index += 1;
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.value()?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => {
                    self.index += 1;
                }
                Some(b']') => {
                    self.index += 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err(format!("expected `,` or `]` at byte {}", self.index)),
            }
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err("unterminated string".to_string());
            };
            self.index += 1;
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(escape) = self.peek() else {
                        return Err("unterminated escape".to_string());
                    };
                    self.index += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.hex4()?;
                            match char::from_u32(code) {
                                Some(ch) => out.push(ch),
                                None => return Err(format!("invalid unicode escape U+{code:04X}")),
                            }
                        }
                        other => return Err(format!("invalid escape `\\{}`", other as char)),
                    }
                }
                0x00..=0x1f => {
                    return Err(format!(
                        "control byte 0x{byte:02x} in string at byte {}",
                        self.index - 1
                    ))
                }
                _ => {
                    // Re-decode the UTF-8 sequence containing this byte. The
                    // descriptors only carry ASCII in practice, but paths may
                    // contain non-ASCII directory names.
                    let start = self.index - 1;
                    let end = utf8_len(byte).min(self.bytes.len() - start);
                    match std::str::from_utf8(&self.bytes[start..start + end]) {
                        Ok(text) => {
                            out.push_str(text);
                            self.index = start + end;
                        }
                        Err(_) => return Err(format!("invalid UTF-8 in string at byte {start}")),
                    }
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let mut value = 0u32;
        for _ in 0..4 {
            let Some(byte) = self.peek() else {
                return Err("truncated unicode escape".to_string());
            };
            self.index += 1;
            let digit = match byte {
                b'0'..=b'9' => u32::from(byte - b'0'),
                b'a'..=b'f' => u32::from(byte - b'a' + 10),
                b'A'..=b'F' => u32::from(byte - b'A' + 10),
                _ => return Err("non-hex digit in unicode escape".to_string()),
            };
            value = value * 16 + digit;
        }
        Ok(value)
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.index;
        if self.peek() == Some(b'-') {
            self.index += 1;
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.index += 1;
        }
        if self.peek() == Some(b'.') {
            self.index += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.index += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.index += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.index += 1;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.index += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.index])
            .map_err(|_| "invalid number".to_string())?;
        text.parse::<f64>()
            .map(Json::Number)
            .map_err(|_| format!("invalid number `{text}`"))
    }
}

/// Expected UTF-8 sequence length from its leading byte.
fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real Arch descriptor (`/usr/share/qemu/firmware/60-edk2-ovmf-x86_64-4m.json`).
    const ARCH: &str = r#"
    {
        "description": "x64 UEFI for x86_64, 4MB FD",
        "interface-types": ["uefi"],
        "mapping": {
            "device": "flash",
            "executable": {
                "filename": "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
                "format": "raw"
            },
            "nvram-template": {
                "filename": "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
                "format": "raw"
            }
        },
        "targets": [
            {
                "architecture": "x86_64",
                "machines": ["pc-i440fx-*", "pc-q35-*"]
            }
        ],
        "features": ["acpi-s3", "acpi-s4", "amd-sev", "verbose-dynamic"],
        "tags": []
    }
    "#;

    /// Ubuntu 24.04 layout, written from the QEMU firmware-descriptor schema
    /// (`/usr/share/qemu/firmware/60-edk2-ovmf-x86_64-4m.json` shape with
    /// Ubuntu's `/usr/share/OVMF` filenames).
    const UBUNTU: &str = r#"
    {
        "description": "UEFI firmware for x86_64 (4MB, no Secure Boot)",
        "interface-types": ["uefi"],
        "mapping": {
            "device": "flash",
            "executable": {
                "filename": "/usr/share/OVMF/OVMF_CODE_4M.fd",
                "format": "raw"
            },
            "nvram-template": {
                "filename": "/usr/share/OVMF/OVMF_VARS_4M.fd",
                "format": "raw"
            }
        },
        "targets": [
            {"architecture": "x86_64", "machines": ["pc-q35-*"]}
        ],
        "features": ["acpi-s3", "acpi-s4"],
        "tags": []
    }
    "#;

    /// Fedora layout, written from the schema; Fedora's descriptors carry
    /// `enrolled-keys` for the Secure Boot variant and plain UEFI otherwise.
    const FEDORA_SECURE: &str = r#"
    {
        "description": "OVMF with Secure Boot and enrolled keys",
        "interface-types": ["uefi"],
        "mapping": {
            "device": "flash",
            "executable": {
                "filename": "/usr/share/edk2/ovmf/OVMF_CODE.secboot.fd",
                "format": "raw"
            },
            "nvram-template": {
                "filename": "/usr/share/edk2/ovmf/OVMF_VARS.secboot.fd",
                "format": "raw"
            }
        },
        "targets": [
            {"architecture": "x86_64", "machines": ["pc-q35-*"]}
        ],
        "features": ["secure-boot", "enrolled-keys", "requires-smm"],
        "tags": []
    }
    "#;

    #[test]
    fn parses_arch_descriptor() {
        let descriptor = parse_descriptor(ARCH).expect("arch descriptor parses");
        assert_eq!(descriptor.interface_types, ["uefi"]);
        assert_eq!(descriptor.targets.len(), 1);
        assert_eq!(descriptor.targets[0].architecture, "x86_64");
        assert_eq!(
            descriptor.executable.filename.as_deref(),
            Some("/usr/share/edk2/x64/OVMF_CODE.4m.fd")
        );
        assert_eq!(
            descriptor
                .nvram_template
                .as_ref()
                .unwrap()
                .filename
                .as_deref(),
            Some("/usr/share/edk2/x64/OVMF_VARS.4m.fd")
        );
    }

    #[test]
    fn arch_descriptor_has_no_forbidden_features() {
        let descriptor = parse_descriptor(ARCH).expect("arch descriptor parses");
        assert!(!descriptor
            .features
            .iter()
            .any(|feature| feature == "secure-boot"));
        assert!(!descriptor
            .features
            .iter()
            .any(|feature| feature == "enrolled-keys"));
    }

    #[test]
    fn ubuntu_descriptor_shape_parses() {
        let descriptor = parse_descriptor(UBUNTU).expect("ubuntu fixture parses");
        assert_eq!(
            descriptor.executable.filename.as_deref(),
            Some("/usr/share/OVMF/OVMF_CODE_4M.fd")
        );
        assert_eq!(descriptor.executable.format.as_deref(), Some("raw"));
    }

    #[test]
    fn rejects_secure_boot_features() {
        let descriptor = parse_descriptor(FEDORA_SECURE).expect("fedora fixture parses");

        // Anchor the rejection on a file that exists so the feature check is
        // the first failure, not the file probe.
        let mut descriptor = descriptor;
        let executable = descriptor.executable.filename.clone().unwrap();
        let nvram = descriptor
            .nvram_template
            .as_ref()
            .unwrap()
            .filename
            .clone()
            .unwrap();
        descriptor.executable.filename = Some(existing(&executable));
        descriptor.nvram_template.as_mut().unwrap().filename = Some(existing(&nvram));

        let reason = select_firmware(&descriptor).unwrap_err();
        assert!(
            reason.contains("secure-boot"),
            "unexpected rejection: {reason}"
        );
    }

    #[test]
    fn rejects_enrolled_keys() {
        let mut descriptor = parse_descriptor(FEDORA_SECURE).unwrap();
        descriptor.features = vec!["enrolled-keys".to_string()];
        let reason = select_firmware(&descriptor).unwrap_err();
        assert!(
            reason.contains("enrolled-keys"),
            "unexpected rejection: {reason}"
        );
    }

    #[test]
    fn rejects_non_q35_machine() {
        let mut descriptor = parse_descriptor(ARCH).unwrap();
        descriptor.targets[0].machines = vec!["pc-i440fx-*".to_string()];
        let reason = select_firmware(&descriptor).unwrap_err();
        assert!(reason.contains("pc-q35"), "unexpected rejection: {reason}");
    }

    #[test]
    fn rejects_non_x86_64_target() {
        let mut descriptor = parse_descriptor(ARCH).unwrap();
        descriptor.targets[0].architecture = "aarch64".to_string();
        let reason = select_firmware(&descriptor).unwrap_err();
        assert!(reason.contains("x86_64"), "unexpected rejection: {reason}");
    }

    #[test]
    fn rejects_bios_only_descriptor() {
        let mut descriptor = parse_descriptor(ARCH).unwrap();
        descriptor.interface_types = vec!["bios".to_string()];
        let reason = select_firmware(&descriptor).unwrap_err();
        assert!(reason.contains("uefi"), "unexpected rejection: {reason}");
    }

    #[test]
    fn rejects_missing_nvram_template() {
        let mut descriptor = parse_descriptor(ARCH).unwrap();
        descriptor.nvram_template = None;
        let reason = select_firmware(&descriptor).unwrap_err();
        assert!(
            reason.contains("nvram-template"),
            "unexpected rejection: {reason}"
        );
    }

    #[test]
    fn rejects_missing_firmware_file() {
        let mut descriptor = parse_descriptor(ARCH).unwrap();
        descriptor.executable.filename = Some("/nonexistent/OVMF_CODE.fd".to_string());
        let reason = select_firmware(&descriptor).unwrap_err();
        assert!(
            reason.contains("does not exist"),
            "unexpected rejection: {reason}"
        );
    }

    #[test]
    fn respects_declared_format() {
        let mut descriptor = parse_descriptor(ARCH).unwrap();
        descriptor.executable.filename = Some(existing("code.fd"));
        descriptor.executable.format = Some("qcow2".to_string());
        descriptor.nvram_template.as_mut().unwrap().filename = Some(existing("vars.fd"));
        descriptor.nvram_template.as_mut().unwrap().format = Some("qcow2".to_string());
        let (firmware, _) = select_firmware(&descriptor).expect("descriptor accepted");
        assert_eq!(firmware.code_format, "qcow2");
        assert_eq!(firmware.vars_format, "qcow2");
    }

    #[test]
    fn rejects_malformed_json() {
        let error = parse_descriptor("{\"interface-types\": [").unwrap_err();
        assert!(!error.is_empty());
        let error = parse_descriptor("not json").unwrap_err();
        assert!(!error.is_empty());
    }

    #[test]
    fn parses_escapes_and_numbers() {
        let descriptor = r#"
        {
            "description": "line\nbreak \u0041",
            "interface-types": ["uefi"],
            "mapping": {
                "executable": {"filename": "a\"b.fd", "format": "raw"},
                "nvram-template": {"filename": "c:\\vars.fd", "format": "raw"}
            },
            "targets": [{"architecture": "x86_64", "machines": ["pc-q35-*"]}],
            "features": [],
            "unknown": [1, -2.5e3, true, false, null]
        }
        "#;
        let parsed = parse_descriptor(descriptor).expect("escaped descriptor parses");
        assert_eq!(parsed.description, "line\nbreak A");
        assert_eq!(parsed.executable.filename.as_deref(), Some("a\"b.fd"));
        assert_eq!(
            parsed.nvram_template.unwrap().filename.as_deref(),
            Some("c:\\vars.fd")
        );
    }

    #[test]
    fn fallback_never_mixes_sizes() {
        let directory = temp_dir("pairs");
        fs::create_dir_all(&directory).unwrap();
        // A 4M code image with a plain vars template must not be paired.
        fs::write(directory.join("OVMF_CODE_4M.fd"), b"code").unwrap();
        fs::write(directory.join("OVMF_VARS.fd"), b"vars").unwrap();

        let mut discovery = Discovery::default();
        probe_fallback_dir(&directory, &mut discovery);
        assert!(discovery.firmware.is_none());
        let rejection = discovery
            .candidates
            .iter()
            .find(|candidate| candidate.label.contains("OVMF_CODE_4M.fd"))
            .expect("4M code candidate recorded");
        assert!(
            rejection.detail.contains("missing variable template"),
            "unexpected detail: {}",
            rejection.detail
        );

        // The matching pair is selected once both halves exist.
        fs::write(directory.join("OVMF_VARS_4M.fd"), b"vars").unwrap();
        let mut discovery = Discovery::default();
        probe_fallback_dir(&directory, &mut discovery);
        let firmware = discovery.firmware.expect("same-family pair selected");
        assert!(firmware.code.ends_with("OVMF_CODE_4M.fd"));
        assert!(firmware.vars.ends_with("OVMF_VARS_4M.fd"));
        let _ = fs::remove_dir_all(&directory);
    }

    /// An existing file path for tests that only care about selection logic.
    fn existing(name: &str) -> String {
        let safe: String = name
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let path = env::temp_dir().join(format!("centaur-test-{}-{safe}", std::process::id()));
        fs::write(&path, b"x").unwrap();
        path.display().to_string()
    }

    fn temp_dir(name: &str) -> PathBuf {
        env::temp_dir().join(format!("centaur-firmware-{}-{name}", std::process::id()))
    }
}
