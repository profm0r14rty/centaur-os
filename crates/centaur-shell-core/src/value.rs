//! Re-export of the shared value types.
//!
//! The types live in `centaur-value` so stream utilities can use them without
//! linking the shell evaluator. This module keeps the historical
//! `centaur_shell_core::value` path working.

pub use centaur_value::*;
