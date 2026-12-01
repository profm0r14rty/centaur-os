#![no_main]

//! Fuzz the typed value wire format.
//!
//! Decoding arbitrary bytes must never panic, loop, or allocate without bound.
//! A value that decodes completely must also re-encode without panicking.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = centaur_wire::decode_frame(data);
    if let Ok((value, used)) = centaur_wire::decode_frame(data) {
        if used == data.len() {
            let _ = centaur_wire::encode_frame(&value);
        }
    }
    let mut buffer = data.to_vec();
    while let Ok(Some(_)) = centaur_wire::take_frame(&mut buffer) {}
});
