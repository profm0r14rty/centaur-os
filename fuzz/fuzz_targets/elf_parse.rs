//! cargo-fuzz target for the `centaur-elf` parser.
//!
//! Feeds arbitrary bytes into [`centaur_elf::Elf::parse`] and asserts only that
//! parsing is total: a malformed image must produce an error, never a panic,
//! hang, or out-of-bounds access. The parser is `#![forbid(unsafe_code)]`, so
//! this target mainly hunts for panics in indexing or arithmetic.
//!
//! Run from the `fuzz/` directory with `cargo fuzz run elf_parse`.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = centaur_elf::Elf::parse(data);
});
