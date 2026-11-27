//! Fuzz the manifest and policy parsers.
//!
//! Both are `forbid(unsafe_code)` and must return an error rather than panic on
//! arbitrary UTF-8 input.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &str| {
    let _ = centaur_manifest::parse_manifest(data);
    let _ = centaur_manifest::parse_policy(data);
});
