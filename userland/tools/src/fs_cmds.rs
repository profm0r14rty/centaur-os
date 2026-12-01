//! Filesystem utilities: find, tree, du, df, and which.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use centaur_abi::FILE_KIND_DIRECTORY;
use centaur_shell_core::value::{format_size, Value};
use centaurlib::fs::{Dir, File};
use centaurlib::sys;

use crate::util;

/// One visited path.
struct Node {
    path: String,
    directory: bool,
    size: u64,
}

/// Walk `path` recursively, including `path` itself.
fn walk(path: &str, depth: usize, out: &mut Vec<Node>) {
    if depth > 64 {
        return;
    }
    let absolute = util::resolve(path);
    let rel = util::relative(&absolute);
    let size = File::open(util::root(), &rel)
        .and_then(|file| file.stat())
        .map(|stat| stat.size)
        .unwrap_or(0);
    let mut dir = match Dir::open(util::root(), &rel) {
        Ok(dir) => dir,
        Err(_) => {
            out.push(Node {
                path: absolute,
                directory: false,
                size,
            });
            return;
        }
    };
    out.push(Node {
        path: absolute.clone(),
        directory: true,
        size: 0,
    });
    let handle = dir.handle();
    let entries = match dir.read_entries() {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries {
        let child = join(&absolute, &entry.name);
        let child_size = File::open_at(
            handle,
            entry.name.as_bytes(),
            centaur_abi::OPEN_READ,
            centaur_abi::RIGHT_READ,
        )
        .and_then(|file| file.stat())
        .map(|stat| stat.size)
        .unwrap_or(0);
        if entry.kind == FILE_KIND_DIRECTORY {
            walk(&child, depth + 1, out);
        } else {
            out.push(Node {
                path: child,
                directory: false,
                size: child_size,
            });
        }
    }
}

fn join(base: &str, name: &str) -> String {
    if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

fn kind_name(directory: bool) -> &'static str {
    if directory {
        "dir"
    } else {
        "file"
    }
}

fn wildcard(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut pattern_index = 0;
    let mut text_index = 0;
    let mut star = None;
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
        } else if let Some(index) = star {
            pattern_index = index + 1;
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

/// `find [PATH...] [-name GLOB] [-type f|d]`.
pub fn find() {
    util::maybe_help("find");
    let argv = util::args();
    let mut roots = Vec::new();
    let mut name: Option<String> = None;
    let mut kind: Option<char> = None;
    let mut index = 1;
    while index < argv.len() {
        match argv[index].as_str() {
            "-name" => {
                index += 1;
                name = argv.get(index).cloned();
            }
            "-type" => {
                index += 1;
                kind = argv.get(index).and_then(|value| value.chars().next());
            }
            other => roots.push(other.to_string()),
        }
        index += 1;
    }
    if roots.is_empty() {
        roots.push(String::from("."));
    }
    let mut nodes = Vec::new();
    for root in &roots {
        walk(root, 0, &mut nodes);
    }
    let mut rows = Vec::new();
    let mut plain = String::new();
    for node in nodes {
        let base = node.path.rsplit('/').next().unwrap_or(&node.path);
        if let Some(name) = &name {
            if !wildcard(name, base) {
                continue;
            }
        }
        if let Some(kind) = kind {
            if (kind == 'd') != node.directory || (kind == 'f') == node.directory {
                continue;
            }
        }
        if util::structured() {
            rows.push(vec![
                Value::Str(node.path.clone()),
                Value::Str(String::from(kind_name(node.directory))),
                Value::Size(node.size),
            ]);
        } else {
            plain.push_str(&node.path);
            plain.push('\n');
        }
    }
    if util::structured() {
        util::emit_rows(&["path", "type", "size"], rows);
    } else {
        util::out(&plain);
    }
}

/// `tree [PATH]`.
pub fn tree() {
    util::maybe_help("tree");
    let argv = util::args();
    let root = argv.get(1).cloned().unwrap_or_else(|| String::from("."));
    let mut nodes = Vec::new();
    walk(&root, 0, &mut nodes);
    if util::structured() {
        let rows = nodes
            .into_iter()
            .map(|node| {
                let depth = node.path.matches('/').count().saturating_sub(1);
                vec![
                    Value::Int(depth as i64),
                    Value::Str(node.path),
                    Value::Str(String::from(kind_name(node.directory))),
                ]
            })
            .collect();
        util::emit_rows(&["depth", "path", "type"], rows);
        return;
    }
    let base = util::resolve(&root);
    if let Some(first) = nodes.first() {
        util::out(&first.path);
        util::out("\n");
    }
    let prefix_len = base.len();
    for node in nodes.iter().skip(1) {
        let depth = node
            .path
            .matches('/')
            .count()
            .saturating_sub(base.matches('/').count());
        for _ in 0..depth {
            util::out("  ");
        }
        let name = node.path.get(prefix_len..).unwrap_or(&node.path);
        let label = if node.directory {
            format!("{}/", name.trim_start_matches('/'))
        } else {
            String::from(name.trim_start_matches('/'))
        };
        util::out(&label);
        util::out("\n");
    }
}

/// `du [-a] [PATH...]`.
pub fn du() {
    util::maybe_help("du");
    let argv = util::args();
    let all = argv.iter().any(|argument| argument == "-a");
    let roots: Vec<String> = argv[1..]
        .iter()
        .filter(|argument| argument.as_str() != "-a")
        .cloned()
        .collect();
    let roots = if roots.is_empty() {
        vec![String::from(".")]
    } else {
        roots
    };
    for root in &roots {
        let mut nodes = Vec::new();
        walk(root, 0, &mut nodes);
        let total: u64 = nodes.iter().map(|node| node.size).sum();
        if util::structured() {
            let mut rows = Vec::new();
            if all {
                for node in nodes {
                    rows.push(vec![Value::Str(node.path), Value::Size(node.size)]);
                }
            }
            rows.push(vec![Value::Str(util::resolve(root)), Value::Size(total)]);
            util::emit_rows(&["path", "size"], rows);
        } else {
            if all {
                for node in nodes {
                    util::out(&format!("{} {}\n", format_size(node.size), node.path));
                }
            }
            util::out(&format!("{} {}\n", format_size(total), root));
        }
    }
}

/// `df`: report the memory-backed initramfs.
pub fn df() {
    util::maybe_help("df");
    let (total, free) = match sys::memory_info() {
        Some(info) => (info.total_bytes, info.free_bytes),
        None => (0, 0),
    };
    let used = total.saturating_sub(free);
    if util::structured() {
        util::emit_rows(
            &["filesystem", "size", "used", "free"],
            vec![vec![
                Value::Str(String::from("initramfs")),
                Value::Size(total),
                Value::Size(used),
                Value::Size(free),
            ]],
        );
        return;
    }
    util::out("Filesystem      Size      Used      Free\n");
    util::out(&format!(
        "initramfs  {:>9} {:>9} {:>9}\n",
        format_size(total),
        format_size(used),
        format_size(free)
    ));
}

/// `which NAME...`.
pub fn which() {
    util::maybe_help("which");
    let argv = util::args();
    let mut rows = Vec::new();
    let mut missing = false;
    for name in &argv[1..] {
        let path = if name.starts_with('/') {
            name.clone()
        } else {
            format!("bin/{name}")
        };
        let rel = util::relative(&path);
        match File::open(util::root(), &rel) {
            Ok(_) => {
                let display = if name.starts_with('/') {
                    path
                } else {
                    format!("/bin/{name}")
                };
                if util::structured() {
                    rows.push(vec![Value::Str(name.clone()), Value::Str(display.clone())]);
                } else {
                    util::out(&display);
                    util::out("\n");
                }
            }
            Err(_) => missing = true,
        }
    }
    if util::structured() {
        util::emit_rows(&["name", "path"], rows);
    }
    centaurlib::exit(if missing { 1 } else { 0 })
}
