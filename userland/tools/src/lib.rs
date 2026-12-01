//! CentaurOS core utilities and the userland shell.
//!
//! Each `[[bin]]` is a three-line wrapper around one module in [`cmds`]. Shared
//! path, output, and table helpers live in [`util`]; the shell host that turns
//! capabilities into [`centaur_shell_core::Host`] lives in [`shell`].

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]

extern crate alloc;

pub mod bench_cmds;
pub mod carc;
pub mod cmds;
pub mod crash_cmds;
pub mod ctop;
pub mod fs_cmds;
pub mod help;
pub mod keys;
pub mod misc_cmds;
pub mod net_cmds;
pub mod shell;
pub mod text_cmds;
pub mod trace_cmds;
pub mod util;

pub use cmds::*;
