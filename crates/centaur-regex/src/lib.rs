//! A small linear-time regular-expression engine.
//!
//! Patterns are parsed into an AST, compiled to a Thompson NFA, and matched by
//! a Pike VM. There is no backtracking, so a pathological pattern cannot blow
//! up on a long line: matching is O(input * program).
//!
//! Supported syntax: literals, `.`, `^`, `$`, `*`, `+`, `?`, alternation `|`,
//! groups `(...)`, classes `[...]` with ranges and `^`, and the escapes
//! `\d \w \s \n \t \r \\ \. \* \+ \? \( \) \[ \] \| \^ \$`.
//!
//! Matching is byte-oriented. That keeps the VM small and linear; `.` matches
//! one byte other than `\n`. The crate is `no_std` and `forbid(unsafe_code)`.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

/// A pattern error with the byte offset where parsing failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegexError {
    /// Byte offset in the pattern.
    pub offset: usize,
    /// What went wrong.
    pub kind: RegexErrorKind,
}

/// Why a pattern was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegexErrorKind {
    /// A group or class was not closed.
    Unclosed,
    /// A `*`, `+`, or `?` had nothing to repeat.
    NothingToRepeat,
    /// A trailing backslash.
    TrailingEscape,
    /// An empty character class.
    EmptyClass,
}

/// A compiled regular expression.
#[derive(Clone, Debug)]
pub struct Regex {
    program: Vec<Inst>,
    classes: Vec<[bool; 256]>,
    start: usize,
}

#[derive(Clone, Debug)]
enum Inst {
    Byte(u8, usize),
    Any(usize),
    Class(usize, usize),
    Split(usize, usize),
    Jump(usize),
    AssertStart(usize),
    AssertEnd(usize),
    Match,
}

/// An AST node.
enum Expr {
    Empty,
    Byte(u8),
    Any,
    Class(usize),
    Start,
    End,
    Concat(Vec<Expr>),
    Alt(Vec<Expr>),
    Star(Box<Expr>),
    Plus(Box<Expr>),
    Question(Box<Expr>),
}

/// Compile `pattern`.
pub fn compile(pattern: &str) -> Result<Regex, RegexError> {
    let mut parser = Parser {
        bytes: pattern.as_bytes(),
        position: 0,
        classes: Vec::new(),
    };
    let expression = parser.parse_alt()?;
    if parser.position < parser.bytes.len() {
        return Err(RegexError {
            offset: parser.position,
            kind: RegexErrorKind::Unclosed,
        });
    }
    let classes = parser.classes;
    let mut compiler = Compiler {
        program: Vec::new(),
    };
    let fragment = compiler.compile(&expression)?;
    let matched = compiler.push(Inst::Match);
    compiler.patch(&fragment.outs, matched);
    Ok(Regex {
        program: compiler.program,
        classes,
        start: fragment.start,
    })
}

impl Regex {
    /// Whether `haystack` contains a match.
    pub fn is_match(&self, haystack: &[u8]) -> bool {
        let size = self.program.len();
        let mut current = ThreadList::new(size);
        let mut next = ThreadList::new(size);
        for position in 0..=haystack.len() {
            current.matched = false;
            // Persisted threads stay in the list, but the new unanchored
            // attempt needs a fresh visited set. Re-mark the threads we carry
            // so a duplicate consuming state is not appended twice.
            current.seen.fill(false);
            let mut mark = 0usize;
            while mark < current.threads.len() {
                let pc = current.threads[mark];
                if let Some(slot) = current.seen.get_mut(pc) {
                    *slot = true;
                }
                mark += 1;
            }
            // Unanchored search: a new attempt starts at every byte.
            current.add(self.start, self, position, haystack.len());
            if current.matched {
                return true;
            }
            if position == haystack.len() {
                break;
            }
            next.reset();
            let byte = haystack[position];
            let mut index = 0usize;
            while index < current.threads.len() {
                let pc = current.threads[index];
                index += 1;
                match self.program[pc] {
                    Inst::Byte(expected, next_pc) if expected == byte => {
                        next.add(next_pc, self, position + 1, haystack.len());
                    }
                    Inst::Any(next_pc) if byte != b'\n' => {
                        next.add(next_pc, self, position + 1, haystack.len());
                    }
                    Inst::Class(class, next_pc) if self.classes[class][byte as usize] => {
                        next.add(next_pc, self, position + 1, haystack.len());
                    }
                    _ => {}
                }
            }
            // An epsilon path reached from the threads we just stepped can
            // land on Match before the next position's start attempt.
            if next.matched {
                return true;
            }
            core::mem::swap(&mut current, &mut next);
        }
        false
    }
}

/// A set of NFA threads at one input position.
struct ThreadList {
    threads: Vec<usize>,
    seen: Vec<bool>,
    matched: bool,
}

impl ThreadList {
    fn new(size: usize) -> Self {
        Self {
            threads: Vec::new(),
            seen: vec![false; size],
            matched: false,
        }
    }

    fn reset(&mut self) {
        self.threads.clear();
        self.seen.fill(false);
        self.matched = false;
    }

    fn add(&mut self, pc: usize, regex: &Regex, position: usize, length: usize) {
        let Some(slot) = self.seen.get(pc) else {
            return;
        };
        if *slot {
            return;
        }
        self.seen[pc] = true;
        match regex.program[pc] {
            Inst::Jump(next) => self.add(next, regex, position, length),
            Inst::Split(first, second) => {
                self.add(first, regex, position, length);
                self.add(second, regex, position, length);
            }
            Inst::AssertStart(next) if position == 0 => self.add(next, regex, position, length),
            Inst::AssertEnd(next) if position == length => self.add(next, regex, position, length),
            Inst::Match => self.matched = true,
            _ => self.threads.push(pc),
        }
    }
}

/// A compiled fragment with unresolved jump slots.
struct Fragment {
    start: usize,
    outs: Vec<(usize, usize)>,
}

struct Compiler {
    program: Vec<Inst>,
}

impl Compiler {
    fn push(&mut self, inst: Inst) -> usize {
        self.program.push(inst);
        self.program.len() - 1
    }

    fn patch(&mut self, outs: &[(usize, usize)], target: usize) {
        for (pc, slot) in outs {
            match (&mut self.program[*pc], slot) {
                (Inst::Byte(_, next), 0)
                | (Inst::Any(next), 0)
                | (Inst::Class(_, next), 0)
                | (Inst::Jump(next), 0)
                | (Inst::AssertStart(next), 0)
                | (Inst::AssertEnd(next), 0) => *next = target,
                (Inst::Split(first, _), 0) => *first = target,
                (Inst::Split(_, second), 1) => *second = target,
                _ => {}
            }
        }
    }

    fn compile(&mut self, expression: &Expr) -> Result<Fragment, RegexError> {
        match expression {
            Expr::Empty => {
                let pc = self.push(Inst::Jump(0));
                Ok(Fragment {
                    start: pc,
                    outs: vec![(pc, 0)],
                })
            }
            Expr::Byte(byte) => {
                let pc = self.push(Inst::Byte(*byte, 0));
                Ok(Fragment {
                    start: pc,
                    outs: vec![(pc, 0)],
                })
            }
            Expr::Any => {
                let pc = self.push(Inst::Any(0));
                Ok(Fragment {
                    start: pc,
                    outs: vec![(pc, 0)],
                })
            }
            Expr::Class(class) => {
                let pc = self.push(Inst::Class(*class, 0));
                Ok(Fragment {
                    start: pc,
                    outs: vec![(pc, 0)],
                })
            }
            Expr::Start => {
                let pc = self.push(Inst::AssertStart(0));
                Ok(Fragment {
                    start: pc,
                    outs: vec![(pc, 0)],
                })
            }
            Expr::End => {
                let pc = self.push(Inst::AssertEnd(0));
                Ok(Fragment {
                    start: pc,
                    outs: vec![(pc, 0)],
                })
            }
            Expr::Concat(parts) => {
                let mut parts = parts.iter();
                let Some(first) = parts.next() else {
                    return self.compile(&Expr::Empty);
                };
                let mut fragment = self.compile(first)?;
                for part in parts {
                    let next = self.compile(part)?;
                    self.patch(&fragment.outs, next.start);
                    fragment.outs = next.outs;
                }
                Ok(fragment)
            }
            Expr::Alt(branches) => {
                let mut branches = branches.iter();
                let Some(first) = branches.next() else {
                    return self.compile(&Expr::Empty);
                };
                let mut fragment = self.compile(first)?;
                for branch in branches {
                    let right = self.compile(branch)?;
                    let split = self.push(Inst::Split(fragment.start, right.start));
                    let mut outs = fragment.outs;
                    outs.extend(right.outs);
                    fragment = Fragment { start: split, outs };
                }
                Ok(fragment)
            }
            Expr::Star(inner) => {
                let split = self.push(Inst::Split(0, 0));
                let child = self.compile(inner)?;
                self.push(Inst::Jump(split));
                self.patch(&child.outs, split);
                self.program[split] = Inst::Split(child.start, 0);
                Ok(Fragment {
                    start: split,
                    outs: vec![(split, 1)],
                })
            }
            Expr::Plus(inner) => {
                let child = self.compile(inner)?;
                let split = self.push(Inst::Split(child.start, 0));
                self.patch(&child.outs, split);
                Ok(Fragment {
                    start: child.start,
                    outs: vec![(split, 1)],
                })
            }
            Expr::Question(inner) => {
                let split = self.push(Inst::Split(0, 0));
                let child = self.compile(inner)?;
                self.program[split] = Inst::Split(child.start, 0);
                let mut outs = child.outs;
                outs.push((split, 1));
                Ok(Fragment { start: split, outs })
            }
        }
    }
}

/// Recursive-descent pattern parser.
struct Parser<'a> {
    bytes: &'a [u8],
    position: usize,
    classes: Vec<[bool; 256]>,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.position += 1;
        Some(byte)
    }

    fn error(&self, kind: RegexErrorKind) -> RegexError {
        RegexError {
            offset: self.position,
            kind,
        }
    }

    fn parse_alt(&mut self) -> Result<Expr, RegexError> {
        let mut branches = vec![self.parse_concat()?];
        while self.peek() == Some(b'|') {
            self.position += 1;
            branches.push(self.parse_concat()?);
        }
        Ok(if branches.len() == 1 {
            branches.pop().unwrap_or(Expr::Empty)
        } else {
            Expr::Alt(branches)
        })
    }

    fn parse_concat(&mut self) -> Result<Expr, RegexError> {
        let mut parts = Vec::new();
        while let Some(byte) = self.peek() {
            if byte == b'|' || byte == b')' {
                break;
            }
            let atom = self.parse_repeat()?;
            parts.push(atom);
        }
        Ok(match parts.len() {
            0 => Expr::Empty,
            1 => parts.pop().unwrap_or(Expr::Empty),
            _ => Expr::Concat(parts),
        })
    }

    fn parse_repeat(&mut self) -> Result<Expr, RegexError> {
        let mut atom = self.parse_atom()?;
        loop {
            match self.peek() {
                Some(b'*') => {
                    self.position += 1;
                    atom = Expr::Star(Box::new(atom));
                }
                Some(b'+') => {
                    self.position += 1;
                    atom = Expr::Plus(Box::new(atom));
                }
                Some(b'?') => {
                    self.position += 1;
                    atom = Expr::Question(Box::new(atom));
                }
                _ => return Ok(atom),
            }
        }
    }

    fn parse_atom(&mut self) -> Result<Expr, RegexError> {
        match self.next() {
            None => Ok(Expr::Empty),
            Some(b'(') => {
                let inner = self.parse_alt()?;
                if self.next() != Some(b')') {
                    return Err(self.error(RegexErrorKind::Unclosed));
                }
                Ok(inner)
            }
            Some(b')') => Err(self.error(RegexErrorKind::Unclosed)),
            Some(b'*') | Some(b'+') | Some(b'?') => {
                Err(self.error(RegexErrorKind::NothingToRepeat))
            }
            Some(b'.') => Ok(Expr::Any),
            Some(b'^') => Ok(Expr::Start),
            Some(b'$') => Ok(Expr::End),
            Some(b'[') => self.parse_class(),
            Some(b'\\') => self.parse_escape(),
            Some(byte) => Ok(Expr::Byte(byte)),
        }
    }

    fn parse_escape(&mut self) -> Result<Expr, RegexError> {
        let Some(byte) = self.next() else {
            return Err(self.error(RegexErrorKind::TrailingEscape));
        };
        let class = match byte {
            b'd' => Some(ascii_class(|b| b.is_ascii_digit())),
            b'w' => Some(ascii_class(|b| b.is_ascii_alphanumeric() || b == b'_')),
            b's' => Some(ascii_class(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))),
            _ => None,
        };
        if let Some(class) = class {
            let index = self.classes.len();
            self.classes.push(class);
            return Ok(Expr::Class(index));
        }
        let literal = match byte {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            other => other,
        };
        Ok(Expr::Byte(literal))
    }

    fn parse_class(&mut self) -> Result<Expr, RegexError> {
        let mut class = [false; 256];
        let negated = self.peek() == Some(b'^');
        if negated {
            self.position += 1;
        }
        let mut first = true;
        loop {
            let Some(byte) = self.next() else {
                return Err(self.error(RegexErrorKind::Unclosed));
            };
            if byte == b']' && !first {
                break;
            }
            first = false;
            let start = if byte == b'\\' {
                let Some(escaped) = self.next() else {
                    return Err(self.error(RegexErrorKind::TrailingEscape));
                };
                match escaped {
                    b'n' => b'\n',
                    b't' => b'\t',
                    b'r' => b'\r',
                    b'd' => {
                        for value in 0..=255u8 {
                            if value.is_ascii_digit() {
                                class[value as usize] = true;
                            }
                        }
                        continue;
                    }
                    b'w' => {
                        for value in 0..=255u8 {
                            if value.is_ascii_alphanumeric() || value == b'_' {
                                class[value as usize] = true;
                            }
                        }
                        continue;
                    }
                    b's' => {
                        for value in *b" \t\r\n" {
                            class[value as usize] = true;
                        }
                        continue;
                    }
                    other => other,
                }
            } else {
                byte
            };
            if self.peek() == Some(b'-') && self.bytes.get(self.position + 1).copied() != Some(b']')
            {
                self.position += 1;
                let end = self.next().ok_or(self.error(RegexErrorKind::Unclosed))?;
                let end = if end == b'\\' {
                    self.next()
                        .ok_or(self.error(RegexErrorKind::TrailingEscape))?
                } else {
                    end
                };
                for value in start..=end {
                    class[value as usize] = true;
                }
            } else {
                class[start as usize] = true;
            }
        }
        if negated {
            class = class.map(|present| !present);
        }
        if !class.iter().any(|present| *present) {
            return Err(self.error(RegexErrorKind::EmptyClass));
        }
        let index = self.classes.len();
        self.classes.push(class);
        Ok(Expr::Class(index))
    }
}

/// Build a byte class from a predicate over ASCII bytes.
fn ascii_class(predicate: impl Fn(u8) -> bool) -> [bool; 256] {
    let mut class = [false; 256];
    for value in 0..=255u8 {
        if predicate(value) {
            class[value as usize] = true;
        }
    }
    class
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, text: &str) -> bool {
        compile(pattern).expect("compile").is_match(text.as_bytes())
    }

    #[test]
    fn literals_and_anchors() {
        assert!(matches("abc", "xxabcxx"));
        assert!(matches("^abc", "abcxx"));
        assert!(!matches("^abc", "xabc"));
        assert!(matches("abc$", "xxabc"));
        assert!(!matches("abc$", "abcx"));
        assert!(matches("^$", ""));
    }

    #[test]
    fn repetition_and_alternation() {
        assert!(matches("ab*c", "ac"));
        assert!(matches("ab*c", "abbbc"));
        assert!(matches("ab+c", "abc"));
        assert!(!matches("ab+c", "ac"));
        assert!(matches("ab?c", "ac"));
        assert!(matches("cat|dog", "a dog here"));
        assert!(!matches("cat|dog", "cow"));
        assert!(matches("(ab)+", "ababab"));
        assert!(!matches("a.*b", "a\nb"));
    }

    #[test]
    fn classes_and_escapes() {
        assert!(matches("[a-c]+", "xxabcxx"));
        assert!(!matches("[^0-9]+", "123"));
        assert!(matches("\\d+", "abc123"));
        assert!(matches("\\w+", "hello_"));
        assert!(matches("\\s+", "a b"));
        assert!(matches("[abc\\d]+", "a1b2"));
        assert!(matches("a\\.b", "a.b"));
        assert!(!matches("a\\.b", "axb"));
    }

    #[test]
    fn bad_patterns_are_rejected() {
        assert!(compile("(").is_err());
        assert!(compile("[abc").is_err());
        assert!(compile("*abc").is_err());
        assert!(compile("abc\\").is_err());
        assert!(compile("[]").is_err());
    }

    #[test]
    fn pathological_patterns_stay_linear() {
        // A backtracking engine would explode here.
        let text = "a".repeat(20_000);
        assert!(!compile("(a*)*b")
            .expect("compile")
            .is_match(text.as_bytes()));
        assert!(compile("a*a*a*a*a*a*a*a*a*a*$")
            .expect("compile")
            .is_match(text.as_bytes()));
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_patterns_never_panic(pattern in ".{0,64}", text in ".{0,128}") {
            if let Ok(regex) = compile(&pattern) {
                let _ = regex.is_match(text.as_bytes());
            }
        }
    }
}
