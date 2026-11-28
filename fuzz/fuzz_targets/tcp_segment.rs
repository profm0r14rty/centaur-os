#![no_main]

//! Feed arbitrary bytes to the TCP segment parser.
//!
//! The parser must never panic, and a segment that parses must have a header
//! length within the documented bounds.

use libfuzzer_sys::fuzz_target;

const A: centaur_net::Ipv4Addr = centaur_net::Ipv4Addr::new([10, 0, 2, 15]);
const B: centaur_net::Ipv4Addr = centaur_net::Ipv4Addr::new([10, 0, 2, 2]);

fuzz_target!(|data: &[u8]| {
    if let Ok(segment) = centaur_net::tcp::segment::parse(A, B, data) {
        assert!((20..=60).contains(&usize::from(segment.header_len)));
        assert!(usize::from(segment.header_len) <= data.len());
    }
});
