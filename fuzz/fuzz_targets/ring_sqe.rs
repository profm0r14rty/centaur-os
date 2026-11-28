#![no_main]

//! Fuzz the submission-queue entry validator.
//!
//! The kernel copies an SQE out of user memory exactly once and then decodes
//! that private copy. This target checks that decoding and validation are total
//! for every 64-byte input and that a well-formed SQE round-trips.

use libfuzzer_sys::fuzz_target;

fn decode(bytes: &[u8]) -> Option<centaur_ring::sqe::Sqe> {
    let array: [u8; 64] = bytes.try_into().ok()?;
    Some(centaur_ring::sqe::Sqe::decode(&array))
}

fuzz_target!(|data: &[u8]| {
    if let Some(sqe) = decode(data) {
        let _ = sqe.is_well_formed();
        let encoded = sqe.encode();
        let round_trip = centaur_ring::sqe::Sqe::decode(&encoded);
        assert_eq!(round_trip, sqe);
        // A well-formed SQE must keep its opcode in range.
        if sqe.is_well_formed() {
            assert!(sqe.opcode <= centaur_ring::sqe::OP_SOCKET_RECV);
        }
    }
    // Also exercise the ring layout constructor, which is fed by userspace.
    if data.len() >= 2 {
        let entries = u32::from(u16::from_le_bytes([data[0], data[1]]));
        let _ = centaur_ring::layout::RingLayout::new(entries, entries);
    }
});
