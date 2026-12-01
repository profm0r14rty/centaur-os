//! CentaurOS shell core: lexer, parser, typed evaluator, and line editor.
//!
//! This crate is pure `no_std` logic with no syscalls. The userland `shell`
//! binary implements [`eval::Host`] with capabilities and process spawning; host
//! tests implement it with an in-memory filesystem. That split is what makes
//! the flagship pipeline testable without booting a machine.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;

pub mod editor;
pub mod eval;
pub mod lexer;
pub mod parser;
pub mod value;

pub use editor::{Action, Completer, Key, LineEditor, NoCompleter};
pub use eval::{normalize_path, render_value, Exec, Host, Shell};
pub use value::{render_table, Table, Value};
