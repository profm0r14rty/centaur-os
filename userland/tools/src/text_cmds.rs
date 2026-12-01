//! Text utilities: grep, sort, uniq, wc, head, tail, cut, tr, and diff.
//!
//! Every command reads stdin when no files are given and emits a typed table
//! when its output is piped.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use centaur_shell_core::value::Value;

use crate::util;

fn read_text(path: &str) -> String {
    match util::open(path) {
        Ok(file) => match file.read_to_end(util::MAX_FILE) {
            Ok(bytes) => String::from_utf8(bytes).unwrap_or_default(),
            Err(error) => util::fail(&format!("{path}: {error}")),
        },
        Err(error) => util::fail(&format!("{path}: {error}")),
    }
}

/// `grep PATTERN [FILE...]`.
pub fn grep() {
    util::maybe_help("grep");
    let argv = util::args();
    let mut ignore_case = false;
    let mut invert = false;
    let mut number = false;
    let mut count_only = false;
    let mut files_only = false;
    let mut literal = false;
    let mut pattern: Option<String> = None;
    let mut files = Vec::new();
    for argument in &argv[1..] {
        match argument.as_str() {
            "-i" => ignore_case = true,
            "-v" => invert = true,
            "-n" => number = true,
            "-c" => count_only = true,
            "-l" => files_only = true,
            "-F" => literal = true,
            _ if pattern.is_none() => pattern = Some(argument.clone()),
            _ => files.push(argument.clone()),
        }
    }
    let Some(pattern) = pattern else {
        util::fail("usage: grep [-i] [-v] [-n] [-c] [-l] [-F] PATTERN [FILE...]");
    };
    let needle = if ignore_case {
        pattern.to_lowercase()
    } else {
        pattern.clone()
    };
    let regex = if literal {
        None
    } else {
        match centaur_regex::compile(&needle) {
            Ok(regex) => Some(regex),
            Err(error) => util::fail(&format!(
                "grep: bad pattern at {}: {:?}",
                error.offset, error.kind
            )),
        }
    };
    let inputs: Vec<(String, String)> = if files.is_empty() {
        vec![(String::from("(standard input)"), util::stdin_text())]
    } else {
        files
            .iter()
            .map(|path| (path.clone(), read_text(path)))
            .collect()
    };
    let multiple = inputs.len() > 1;
    let mut any = false;
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut plain = String::new();
    let mut counts: Vec<Vec<Value>> = Vec::new();
    let mut matched_files: Vec<String> = Vec::new();
    for (path, text) in inputs {
        let mut count = 0i64;
        for (index, line) in text.lines().enumerate() {
            let haystack = if ignore_case {
                line.to_lowercase()
            } else {
                line.to_string()
            };
            let matched = match &regex {
                Some(regex) => regex.is_match(haystack.as_bytes()),
                None => haystack.contains(&needle),
            };
            if matched == invert {
                continue;
            }
            any = true;
            count += 1;
            if count_only || files_only {
                continue;
            }
            if util::structured() {
                rows.push(alloc::vec![
                    Value::Str(path.clone()),
                    Value::Int((index + 1) as i64),
                    Value::Str(line.to_string()),
                ]);
            } else {
                if multiple {
                    plain.push_str(&path);
                    plain.push(':');
                }
                if number {
                    plain.push_str(&format!("{}:", index + 1));
                }
                plain.push_str(line);
                plain.push('\n');
            }
        }
        if count_only {
            counts.push(alloc::vec![Value::Str(path.clone()), Value::Int(count)]);
        }
        if files_only && count > 0 {
            matched_files.push(path);
        }
    }
    if count_only {
        if util::structured() {
            util::emit_rows(&["path", "count"], counts);
        } else {
            for row in counts {
                util::out(&format!("{}\n", row[1].display()));
            }
        }
    } else if files_only {
        if util::structured() {
            util::emit_rows(
                &["path"],
                matched_files
                    .into_iter()
                    .map(|path| alloc::vec![Value::Str(path)])
                    .collect(),
            );
        } else {
            for path in matched_files {
                util::out(&path);
                util::out("\n");
            }
        }
    } else if util::structured() {
        util::emit_rows(&["path", "line", "text"], rows);
    } else {
        util::out(&plain);
    }
    centaurlib::exit(if any { 0 } else { 1 })
}

/// `sort [-r] [-n] [-k N]`.
pub fn sort() {
    util::maybe_help("sort");
    let argv = util::args();
    let mut reverse = false;
    let mut numeric = false;
    let mut key = 0usize;
    let mut index = 1;
    while index < argv.len() {
        match argv[index].as_str() {
            "-r" => reverse = true,
            "-n" => numeric = true,
            "-k" => {
                index += 1;
                key = argv
                    .get(index)
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(0);
            }
            _ => {}
        }
        index += 1;
    }
    let mut lines = util::stdin_lines();
    lines.sort_by(|left, right| {
        let left_key = field(left, key);
        let right_key = field(right, key);
        let ordering = if numeric {
            let left_number = left_key.parse::<f64>().unwrap_or(0.0);
            let right_number = right_key.parse::<f64>().unwrap_or(0.0);
            left_number
                .partial_cmp(&right_number)
                .unwrap_or(Ordering::Equal)
        } else {
            left_key.cmp(right_key)
        };
        if reverse {
            ordering.reverse()
        } else {
            ordering
        }
    });
    emit_lines(lines);
}

fn field(line: &str, key: usize) -> &str {
    if key == 0 {
        line
    } else {
        line.split_whitespace().nth(key - 1).unwrap_or("")
    }
}

/// `uniq [-c]`.
pub fn uniq() {
    util::maybe_help("uniq");
    let argv = util::args();
    let counts = argv.iter().any(|argument| argument == "-c");
    let lines = util::stdin_lines();
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut plain = String::new();
    let mut index = 0usize;
    while index < lines.len() {
        let mut end = index + 1;
        while end < lines.len() && lines[end] == lines[index] {
            end += 1;
        }
        let count = (end - index) as i64;
        if counts {
            if util::structured() {
                rows.push(alloc::vec![
                    Value::Int(count),
                    Value::Str(lines[index].clone())
                ]);
            } else {
                plain.push_str(&format!("{count} {}\n", lines[index]));
            }
        } else if util::structured() {
            rows.push(alloc::vec![Value::Str(lines[index].clone())]);
        } else {
            plain.push_str(&lines[index]);
            plain.push('\n');
        }
        index = end;
    }
    if util::structured() {
        if counts {
            util::emit_rows(&["count", "line"], rows);
        } else {
            util::emit_rows(&["line"], rows);
        }
    } else {
        util::out(&plain);
    }
}

/// `wc [-l] [-w] [-c]`.
pub fn wc() {
    util::maybe_help("wc");
    let argv = util::args();
    let text = util::stdin_text();
    let lines = text.lines().count() as u64;
    let words = text.split_whitespace().count() as u64;
    let bytes = text.len() as u64;
    let show_lines = argv.iter().any(|argument| argument == "-l");
    let show_words = argv.iter().any(|argument| argument == "-w");
    let show_bytes = argv.iter().any(|argument| argument == "-c");
    let all = !show_lines && !show_words && !show_bytes;
    if util::structured() {
        util::emit_rows(
            &["lines", "words", "bytes"],
            alloc::vec![alloc::vec![
                Value::Size(lines),
                Value::Size(words),
                Value::Size(bytes)
            ]],
        );
        return;
    }
    let mut parts = Vec::new();
    if all || show_lines {
        parts.push(format!("{lines}"));
    }
    if all || show_words {
        parts.push(format!("{words}"));
    }
    if all || show_bytes {
        parts.push(format!("{bytes}"));
    }
    util::out(&parts.join(" "));
    util::out("\n");
}

fn line_limit(default: usize) -> (bool, usize, Vec<String>) {
    let argv = util::args();
    let mut tail = false;
    let mut count = default;
    let mut files = Vec::new();
    let mut index = 1;
    while index < argv.len() {
        match argv[index].as_str() {
            "-n" => {
                index += 1;
                count = argv
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(default);
            }
            "-f" => tail = true,
            other => files.push(other.to_string()),
        }
        index += 1;
    }
    (tail, count, files)
}

/// Select `count` head or tail lines.
fn head_tail(default: usize, tail: bool) {
    let (flag_tail, count, files) = line_limit(default);
    let tail = tail || flag_tail;
    let text = if files.is_empty() {
        util::stdin_text()
    } else {
        files
            .iter()
            .map(|path| read_text(path))
            .collect::<Vec<String>>()
            .join("")
    };
    let lines: Vec<String> = text.lines().map(String::from).collect();
    let selected: Vec<String> = if tail {
        let start = lines.len().saturating_sub(count);
        lines[start..].to_vec()
    } else {
        lines.into_iter().take(count).collect()
    };
    emit_lines(selected);
}

/// `head [-n N] [FILE...]`.
pub fn head() {
    util::maybe_help("head");
    head_tail(10, false);
}

/// `tail [-n N] [FILE...]`.
pub fn tail() {
    util::maybe_help("tail");
    head_tail(10, true);
}

/// `cut -d CHAR -f LIST`.
pub fn cut() {
    util::maybe_help("cut");
    let argv = util::args();
    let mut delimiter = '\t';
    let mut fields = String::from("1");
    let mut index = 1;
    while index < argv.len() {
        match argv[index].as_str() {
            "-d" => {
                index += 1;
                if let Some(value) = argv.get(index).and_then(|value| value.chars().next()) {
                    delimiter = value;
                }
            }
            "-f" => {
                index += 1;
                if let Some(value) = argv.get(index) {
                    fields = value.clone();
                }
            }
            _ => {}
        }
        index += 1;
    }
    let selected = parse_field_list(&fields);
    let mut out = String::new();
    for line in util::stdin_lines() {
        let cells: Vec<&str> = line.split(delimiter).collect();
        let mut chosen = Vec::new();
        for field in &selected {
            if let Some(cell) = field.checked_sub(1).and_then(|index| cells.get(index)) {
                chosen.push(*cell);
            }
        }
        out.push_str(&chosen.join(&delimiter.to_string()));
        out.push('\n');
    }
    if util::structured() {
        emit_lines(out.lines().map(String::from).collect());
    } else {
        util::out(&out);
    }
}

fn parse_field_list(text: &str) -> Vec<usize> {
    let mut fields = Vec::new();
    for part in text.split(',') {
        if let Some((start, end)) = part.split_once('-') {
            let start = start.parse::<usize>().unwrap_or(0);
            let end = end.parse::<usize>().unwrap_or(start);
            for field in start..=end.max(start) {
                fields.push(field);
            }
        } else if let Ok(field) = part.parse::<usize>() {
            fields.push(field);
        }
    }
    fields
}

/// `tr [-d] SET1 [SET2]`.
pub fn tr() {
    util::maybe_help("tr");
    let argv = util::args();
    let delete = argv.iter().any(|argument| argument == "-d");
    let sets: Vec<&String> = argv[1..]
        .iter()
        .filter(|argument| argument.as_str() != "-d")
        .collect();
    let Some(first) = sets.first() else {
        util::fail("usage: tr [-d] SET1 [SET2]");
    };
    let first = expand_set(first);
    let second = sets.get(1).map(|set| expand_set(set)).unwrap_or_default();
    let text = util::stdin_text();
    let mut out = String::new();
    for character in text.chars() {
        if let Some(index) = first.iter().position(|candidate| *candidate == character) {
            if delete {
                continue;
            }
            out.push(*second.get(index).unwrap_or(&character));
        } else if !delete {
            out.push(character);
        }
    }
    if util::structured() {
        emit_lines(out.lines().map(String::from).collect());
    } else {
        util::out(&out);
    }
}

/// `diff OLD NEW`.
pub fn diff() {
    util::maybe_help("diff");
    let argv = util::args();
    let old = match argv.get(1) {
        Some(path) => read_text(path),
        None => util::stdin_text(),
    };
    let Some(new_path) = argv.get(2) else {
        util::fail("usage: diff OLD NEW");
    };
    let new = read_text(new_path);
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let script = centaur_diff::diff_lines(&old_lines, &new_lines);
    let changed = script
        .iter()
        .any(|line| line.kind != centaur_diff::Kind::Equal);
    if util::structured() {
        let rows = script
            .iter()
            .map(|line| {
                alloc::vec![
                    Value::Str(
                        match line.kind {
                            centaur_diff::Kind::Equal => " ",
                            centaur_diff::Kind::Delete => "-",
                            centaur_diff::Kind::Insert => "+",
                        }
                        .to_string(),
                    ),
                    Value::Str(line.text.clone()),
                ]
            })
            .collect();
        util::emit_rows(&["kind", "text"], rows);
    } else {
        for line in &script {
            let marker = match line.kind {
                centaur_diff::Kind::Equal => ' ',
                centaur_diff::Kind::Delete => '-',
                centaur_diff::Kind::Insert => '+',
            };
            util::out(&format!("{marker}{}\n", line.text));
        }
    }
    centaurlib::exit(if changed { 1 } else { 0 })
}

/// Expand a `tr` set, including `a-z` ranges.
fn expand_set(text: &str) -> Vec<char> {
    let characters: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < characters.len() {
        if index + 2 < characters.len() && characters[index + 1] == '-' {
            let start = characters[index] as u32;
            let end = characters[index + 2] as u32;
            if start <= end {
                for value in start..=end {
                    if let Some(character) = char::from_u32(value) {
                        out.push(character);
                    }
                }
                index += 3;
                continue;
            }
        }
        out.push(characters[index]);
        index += 1;
    }
    out
}

fn emit_lines(lines: Vec<String>) {
    if util::structured() {
        util::emit_rows(
            &["line"],
            lines
                .into_iter()
                .map(|line| alloc::vec![Value::Str(line)])
                .collect(),
        );
    } else {
        for line in lines {
            util::out(&line);
            util::out("\n");
        }
    }
}
