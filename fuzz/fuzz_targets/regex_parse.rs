#![no_main]

//! Fuzz the regex parser and Pike VM.
//!
//! Compilation and matching must stay linear and panic-free on arbitrary bytes.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = core::str::from_utf8(data) else {
        return;
    };
    let mut parts = text.splitn(2, '\n');
    let pattern = parts.next().unwrap_or("");
    let haystack = parts.next().unwrap_or("");
    if let Ok(regex) = centaur_regex::compile(pattern) {
        let _ = regex.is_match(haystack.as_bytes());
    }
});
