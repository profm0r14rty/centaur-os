//! `cen` — the CentaurOS shell and script runner.
//!
//! `cen script.cen` runs a script; `cen` starts the interactive shell.

#![no_std]
#![no_main]

#[no_mangle]
extern "C" fn user_main() {
    centaur_utils::shell::main();
}
