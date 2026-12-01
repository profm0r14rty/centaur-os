#![no_main]

//! Fuzz the shell lexer and parser.
//!
//! The shell core is `#![forbid(unsafe_code)]` and must never panic, hang, or
//! index out of bounds on arbitrary input. A token stream that the lexer
//! accepts must either parse or return a diagnostic.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &str| {
    if let Ok(tokens) = centaur_shell_core::lexer::lex(data) {
        let _ = centaur_shell_core::parser::parse(&tokens);
        let _ = centaur_shell_core::parser::parse_script(&tokens);
    }
    // The line editor is on the interactive input path too.
    let mut editor = centaur_shell_core::LineEditor::new();
    for byte in data.bytes() {
        let key = match byte {
            b'\r' | b'\n' => centaur_shell_core::Key::Enter,
            0x7f => centaur_shell_core::Key::Backspace,
            b'\t' => centaur_shell_core::Key::Tab,
            byte if byte.is_ascii_graphic() || byte == b' ' => {
                centaur_shell_core::Key::Char(char::from(byte))
            }
            _ => continue,
        };
        let _ = editor.handle(key, &mut centaur_shell_core::NoCompleter);
    }
});
