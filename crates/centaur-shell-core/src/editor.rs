//! A pure line editor: keys in, buffer and actions out.
//!
//! The editor has no terminal or filesystem dependencies, so the same key
//! sequences that a PTY or the PS/2 keyboard produces can be injected in tests.
//! Cursor movement, history, a kill ring, and tab completion live here; the
//! caller renders [`LineEditor::buffer`] and executes submitted lines.

use alloc::string::String;
use alloc::vec::Vec;

/// One logical key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// A printable character.
    Char(char),
    /// Submit the line.
    Enter,
    /// Delete the character before the cursor.
    Backspace,
    /// Delete the character under the cursor.
    Delete,
    /// Move left.
    Left,
    /// Move right.
    Right,
    /// Move to the start.
    Home,
    /// Move to the end.
    End,
    /// Previous history entry.
    Up,
    /// Next history entry.
    Down,
    /// Complete the current word.
    Tab,
    /// Cancel the line.
    CtrlC,
    /// End-of-file on an empty line.
    CtrlD,
    /// Move to the start (`Ctrl-A`).
    CtrlA,
    /// Move to the end (`Ctrl-E`).
    CtrlE,
    /// Kill to end of line (`Ctrl-K`).
    CtrlK,
    /// Kill to start of line (`Ctrl-U`).
    CtrlU,
    /// Kill the previous word (`Ctrl-W`).
    CtrlW,
    /// Yank the kill ring (`Ctrl-Y`).
    CtrlY,
}

/// What the editor wants the caller to do next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Keep reading keys.
    Pending,
    /// The line was submitted.
    Submit(String),
    /// The line was cancelled.
    Cancel,
    /// End-of-file was requested on an empty line.
    Exit,
    /// A completion was attempted (the caller may re-render).
    Completion,
}

/// Supplies tab-completion candidates for a prefix.
pub trait Completer {
    /// Return candidates for `prefix`, in any order.
    fn complete(&mut self, prefix: &str) -> Vec<String>;
}

/// A completer with no candidates.
pub struct NoCompleter;

impl Completer for NoCompleter {
    fn complete(&mut self, _prefix: &str) -> Vec<String> {
        Vec::new()
    }
}

/// The editable line and its history.
pub struct LineEditor {
    buffer: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    history_index: Option<usize>,
    draft: String,
    kill_ring: String,
}

impl Default for LineEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl LineEditor {
    /// A fresh editor.
    pub fn new() -> Self {
        Self {
            buffer: Vec::new(),
            cursor: 0,
            history: Vec::new(),
            history_index: None,
            draft: String::new(),
            kill_ring: String::new(),
        }
    }

    /// The current line.
    pub fn buffer(&self) -> String {
        self.buffer.iter().collect()
    }

    /// The cursor position, in characters.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// The history, oldest first.
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// The most recently killed text.
    pub fn kill_ring(&self) -> &str {
        &self.kill_ring
    }

    /// Replace the history (for tests and session restore).
    pub fn set_history(&mut self, history: Vec<String>) {
        self.history = history;
    }

    /// Feed one key.
    pub fn handle(&mut self, key: Key, completer: &mut dyn Completer) -> Action {
        match key {
            Key::Char(character) => {
                self.buffer.insert(self.cursor, character);
                self.cursor += 1;
                Action::Pending
            }
            Key::Enter => {
                let line = self.buffer();
                self.buffer.clear();
                self.cursor = 0;
                self.history_index = None;
                self.draft.clear();
                if !line.trim().is_empty() {
                    self.history.push(line.clone());
                }
                Action::Submit(line)
            }
            Key::Backspace => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.buffer.remove(self.cursor);
                }
                Action::Pending
            }
            Key::Delete => {
                if self.cursor < self.buffer.len() {
                    self.buffer.remove(self.cursor);
                }
                Action::Pending
            }
            Key::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                Action::Pending
            }
            Key::Right => {
                if self.cursor < self.buffer.len() {
                    self.cursor += 1;
                }
                Action::Pending
            }
            Key::Home | Key::CtrlA => {
                self.cursor = 0;
                Action::Pending
            }
            Key::End | Key::CtrlE => {
                self.cursor = self.buffer.len();
                Action::Pending
            }
            Key::Up => {
                self.remember_draft();
                match self.history_index {
                    None if !self.history.is_empty() => {
                        let index = self.history.len() - 1;
                        self.load_history(index);
                    }
                    Some(0) => {}
                    Some(index) => {
                        let index = index - 1;
                        self.load_history(index);
                    }
                    None => {}
                }
                Action::Pending
            }
            Key::Down => {
                match self.history_index {
                    Some(index) if index + 1 < self.history.len() => {
                        let index = index + 1;
                        self.load_history(index);
                    }
                    Some(_) => {
                        self.restore_draft();
                    }
                    None => {}
                }
                Action::Pending
            }
            Key::Tab => {
                self.complete(completer);
                Action::Completion
            }
            Key::CtrlC => {
                self.buffer.clear();
                self.cursor = 0;
                self.history_index = None;
                self.draft.clear();
                Action::Cancel
            }
            Key::CtrlD => {
                if self.buffer.is_empty() {
                    Action::Exit
                } else {
                    if self.cursor < self.buffer.len() {
                        self.buffer.remove(self.cursor);
                    }
                    Action::Pending
                }
            }
            Key::CtrlK => {
                let killed: String = self.buffer.drain(self.cursor..).collect();
                self.kill_ring = killed;
                Action::Pending
            }
            Key::CtrlU => {
                let killed: String = self.buffer.drain(..self.cursor).collect();
                self.cursor = 0;
                self.kill_ring = killed;
                Action::Pending
            }
            Key::CtrlW => {
                let mut start = self.cursor;
                while start > 0 && self.buffer[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !self.buffer[start - 1].is_whitespace() {
                    start -= 1;
                }
                let killed: String = self.buffer.drain(start..self.cursor).collect();
                self.cursor = start;
                self.kill_ring = killed;
                Action::Pending
            }
            Key::CtrlY => {
                for character in self.kill_ring.chars() {
                    self.buffer.insert(self.cursor, character);
                    self.cursor += 1;
                }
                Action::Pending
            }
        }
    }

    /// A prompt plus the buffer with the display cursor moved back.
    pub fn render(&self, prompt: &str) -> String {
        let mut out = String::new();
        out.push('\r');
        out.push_str(prompt);
        out.push_str(&self.buffer());
        let behind = self.buffer.len().saturating_sub(self.cursor);
        if behind > 0 {
            out.push_str("\x1b[");
            out.push_str(&format_u32(behind as u32));
            out.push('D');
        }
        out.push_str("\x1b[K");
        out
    }

    fn remember_draft(&mut self) {
        if self.history_index.is_none() {
            self.draft = self.buffer();
        }
    }

    fn load_history(&mut self, index: usize) {
        self.history_index = Some(index);
        self.buffer = self.history[index].chars().collect();
        self.cursor = self.buffer.len();
    }

    fn restore_draft(&mut self) {
        self.history_index = None;
        self.buffer = self.draft.chars().collect();
        self.cursor = self.buffer.len();
    }

    /// Complete the word before the cursor.
    fn complete(&mut self, completer: &mut dyn Completer) {
        let start = self.word_start();
        let prefix: String = self.buffer[start..self.cursor].iter().collect();
        let mut candidates = completer.complete(&prefix);
        if candidates.is_empty() {
            return;
        }
        candidates.sort();
        candidates.dedup();
        let common = common_prefix(&candidates);
        if common.len() > prefix.len() || candidates.len() == 1 {
            let replacement: Vec<char> = common.chars().collect();
            self.buffer.splice(start..self.cursor, replacement);
            self.cursor = start + common.chars().count();
            if candidates.len() == 1 {
                self.buffer.insert(self.cursor, ' ');
                self.cursor += 1;
            }
        }
    }

    /// Start of the word before the cursor.
    fn word_start(&self) -> usize {
        let mut start = self.cursor;
        while start > 0 && !self.buffer[start - 1].is_whitespace() {
            start -= 1;
        }
        start
    }
}

/// Format a `u32` without pulling in formatting machinery.
fn format_u32(value: u32) -> String {
    let mut digits = String::new();
    let mut value = value;
    if value == 0 {
        return String::from("0");
    }
    while value > 0 {
        digits.insert(0, (b'0' + (value % 10) as u8) as char);
        value /= 10;
    }
    digits
}

/// Longest common prefix of `candidates`.
pub fn common_prefix(candidates: &[String]) -> String {
    let Some(first) = candidates.first() else {
        return String::new();
    };
    let mut length = first.chars().count();
    for candidate in &candidates[1..] {
        let shared = first
            .chars()
            .zip(candidate.chars())
            .take_while(|(left, right)| left == right)
            .count();
        length = length.min(shared);
    }
    first.chars().take(length).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    struct MockCompleter {
        candidates: Vec<String>,
    }

    impl Completer for MockCompleter {
        fn complete(&mut self, prefix: &str) -> Vec<String> {
            self.candidates
                .iter()
                .filter(|candidate| candidate.starts_with(prefix))
                .cloned()
                .collect()
        }
    }

    fn completer() -> MockCompleter {
        MockCompleter {
            candidates: vec![
                String::from("ls"),
                String::from("list"),
                String::from("cat"),
                String::from("cd"),
            ],
        }
    }

    fn type_keys(editor: &mut LineEditor, keys: &[Key]) -> Vec<Action> {
        let mut completer = completer();
        keys.iter()
            .map(|key| editor.handle(*key, &mut completer))
            .collect()
    }

    #[test]
    fn typing_and_submitting() {
        let mut editor = LineEditor::new();
        let actions = type_keys(&mut editor, &[Key::Char('l'), Key::Char('s'), Key::Enter]);
        assert_eq!(actions[2], Action::Submit(String::from("ls")));
        assert_eq!(editor.buffer(), "");
        assert_eq!(editor.history(), &[String::from("ls")]);
    }

    #[test]
    fn cursor_movement_and_editing() {
        let mut editor = LineEditor::new();
        type_keys(
            &mut editor,
            &[
                Key::Char('a'),
                Key::Char('c'),
                Key::Left,
                Key::Char('b'),
                Key::End,
                Key::Backspace,
            ],
        );
        assert_eq!(editor.buffer(), "ab");
        assert_eq!(editor.cursor(), 2);
        type_keys(&mut editor, &[Key::Home, Key::Delete]);
        assert_eq!(editor.buffer(), "b");
    }

    #[test]
    fn history_navigation_restores_the_draft() {
        let mut editor = LineEditor::new();
        type_keys(
            &mut editor,
            &[Key::Char('o'), Key::Char('n'), Key::Char('e'), Key::Enter],
        );
        type_keys(
            &mut editor,
            &[Key::Char('t'), Key::Char('w'), Key::Char('o'), Key::Enter],
        );
        type_keys(&mut editor, &[Key::Char('x')]);
        type_keys(&mut editor, &[Key::Up]);
        assert_eq!(editor.buffer(), "two");
        type_keys(&mut editor, &[Key::Up]);
        assert_eq!(editor.buffer(), "one");
        type_keys(&mut editor, &[Key::Down, Key::Down]);
        assert_eq!(editor.buffer(), "x");
    }

    #[test]
    fn tab_completes_a_common_prefix_and_adds_a_space() {
        let mut editor = LineEditor::new();
        type_keys(&mut editor, &[Key::Char('l'), Key::Char('i'), Key::Tab]);
        assert_eq!(editor.buffer(), "list ");
        let mut editor = LineEditor::new();
        let mut completer = check_completer();
        type_keys_with(
            &mut editor,
            &[Key::Char('c'), Key::Char('a'), Key::Tab],
            &mut completer,
        );
        assert_eq!(editor.buffer(), "cat ");
    }

    fn check_completer() -> MockCompleter {
        MockCompleter {
            candidates: vec![String::from("cat"), String::from("cd")],
        }
    }

    fn type_keys_with(editor: &mut LineEditor, keys: &[Key], completer: &mut dyn Completer) {
        for key in keys {
            editor.handle(*key, completer);
        }
    }

    #[test]
    fn kill_ring_cuts_and_yanks() {
        let mut editor = LineEditor::new();
        type_keys(
            &mut editor,
            &[
                Key::Char('o'),
                Key::Char('n'),
                Key::Char('e'),
                Key::Char(' '),
                Key::Char('t'),
                Key::Char('w'),
                Key::Char('o'),
                Key::CtrlW,
            ],
        );
        assert_eq!(editor.buffer(), "one ");
        assert_eq!(editor.kill_ring(), "two");
        type_keys(&mut editor, &[Key::CtrlY]);
        assert_eq!(editor.buffer(), "one two");
        type_keys(&mut editor, &[Key::Home, Key::CtrlK]);
        assert_eq!(editor.buffer(), "");
        assert_eq!(editor.kill_ring(), "one two");
    }

    #[test]
    fn ctrl_c_clears_and_ctrl_d_exits_when_empty() {
        let mut editor = LineEditor::new();
        no_completer(&mut editor, &[Key::Char('x')]);
        assert_eq!(no_completer(&mut editor, &[Key::CtrlC])[0], Action::Cancel);
        assert_eq!(editor.buffer(), "");
        assert_eq!(no_completer(&mut editor, &[Key::CtrlD])[0], Action::Exit);
    }

    fn no_completer(editor: &mut LineEditor, keys: &[Key]) -> Vec<Action> {
        let mut completer = NoCompleter;
        keys.iter()
            .map(|key| editor.handle(*key, &mut completer))
            .collect()
    }

    #[test]
    fn render_leaves_the_cursor_in_place() {
        let mut editor = LineEditor::new();
        type_keys(
            &mut editor,
            &[Key::Char('a'), Key::Char('b'), Key::Char('c'), Key::Left],
        );
        let rendered = editor.render("$ ");
        assert!(rendered.starts_with("\r$ abc"));
        assert!(rendered.contains("\x1b[1D"));
    }

    #[test]
    fn common_prefix_handles_unicode() {
        assert_eq!(
            common_prefix(&[String::from("héllo"), String::from("hélix")]),
            String::from("hél")
        );
    }
}
