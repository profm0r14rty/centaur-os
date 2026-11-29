#![deny(missing_docs)]
//! ChaCha20-based cryptographically secure random number generator.
//!
//! The generator follows the fast-key-erasure construction: each 64-byte
//! ChaCha20 block is split into a new 32-byte key and 32 bytes of output. The
//! key is replaced before the output is handed to a caller, so a later
//! compromise of the generator state does not reveal past output.
//!
//! The block function and keystream are verified against the RFC 8439 test
//! vectors in the unit tests. The kernel supplies a 256-bit seed gathered from
//! `RDSEED`/`RDRAND` plus TSC jitter.
//!
//! This crate is deliberately dependency-free and `no_std`.

#![no_std]

/// Number of ChaCha20 rounds.
pub const ROUNDS: usize = 20;

/// The ChaCha20 constants: `"expand 32-byte k"`.
const CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

/// Read four little-endian bytes from `bytes` at `offset`.
fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// The ChaCha20 quarter round.
#[inline(always)]
fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(12);
    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(7);
}

/// Compute a 64-byte ChaCha20 keystream block.
///
/// `counter` is the 32-bit block counter, `nonce` the 96-bit nonce. The output
/// is the RFC 8439 block: 64 bytes in little-endian word order.
pub fn block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut state = [0u32; 16];
    state[..4].copy_from_slice(&CONSTANTS);
    for (index, word) in state[4..12].iter_mut().enumerate() {
        *word = le32(key, index * 4);
    }
    state[12] = counter;
    for (index, word) in state[13..16].iter_mut().enumerate() {
        *word = le32(nonce, index * 4);
    }

    let mut working = state;
    for _ in 0..ROUNDS / 2 {
        // Column round.
        quarter_round(&mut working, 0, 4, 8, 12);
        quarter_round(&mut working, 1, 5, 9, 13);
        quarter_round(&mut working, 2, 6, 10, 14);
        quarter_round(&mut working, 3, 7, 11, 15);
        // Diagonal round.
        quarter_round(&mut working, 0, 5, 10, 15);
        quarter_round(&mut working, 1, 6, 11, 12);
        quarter_round(&mut working, 2, 7, 8, 13);
        quarter_round(&mut working, 3, 4, 9, 14);
    }

    let mut output = [0u8; 64];
    for (index, word) in working.iter().enumerate() {
        let value = word.wrapping_add(state[index]);
        output[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    output
}

/// XOR a buffer with the ChaCha20 keystream starting at `counter`.
///
/// This is the RFC 8439 encryption primitive; the CSPRNG below uses it only
/// through [`block`].
pub fn apply_keystream(key: &[u8; 32], nonce: &[u8; 12], counter: u32, data: &mut [u8]) {
    let mut block_counter = counter;
    for chunk in data.chunks_mut(64) {
        let stream = block(key, block_counter, nonce);
        for (byte, mask) in chunk.iter_mut().zip(stream.iter()) {
            *byte ^= *mask;
        }
        block_counter = block_counter.wrapping_add(1);
    }
}

/// Size of the seed/key in bytes.
pub const KEY_LEN: usize = 32;
/// Size of the nonce in bytes.
pub const NONCE_LEN: usize = 12;

/// A fast-key-erasure ChaCha20 generator.
///
/// Output is produced 32 bytes at a time. Every refill derives a fresh key from
/// the first half of a block and returns the second half, so the generator never
/// returns bytes that remain in its key state.
#[derive(Clone)]
pub struct Rng {
    key: [u8; KEY_LEN],
    nonce: [u8; NONCE_LEN],
    counter: u32,
    buffer: [u8; 32],
    used: usize,
}

impl Rng {
    /// Create a generator from a 256-bit seed.
    ///
    /// The nonce starts at zero; the seed is expected to be unique per boot.
    pub const fn from_seed(seed: [u8; KEY_LEN]) -> Self {
        Self {
            key: seed,
            nonce: [0; NONCE_LEN],
            counter: 0,
            buffer: [0; 32],
            // An empty buffer forces a refill before the first output byte.
            used: 32,
        }
    }

    /// Mix fresh entropy into the key and discard buffered output.
    ///
    /// XOR is sufficient here because the incoming key is already a uniformly
    /// random 256-bit value; the counter and buffer reset ensure the next block
    /// uses the new key.
    pub fn reseed(&mut self, entropy: &[u8; KEY_LEN]) {
        for (key, fresh) in self.key.iter_mut().zip(entropy.iter()) {
            *key ^= *fresh;
        }
        self.counter = self.counter.wrapping_add(1);
        self.used = self.buffer.len();
    }

    /// Return the current block counter (useful for diagnostics).
    pub const fn counter(&self) -> u32 {
        self.counter
    }

    /// Refill the output buffer and rekey.
    fn refill(&mut self) {
        let stream = block(&self.key, self.counter, &self.nonce);
        self.counter = self.counter.wrapping_add(1);
        self.key.copy_from_slice(&stream[..KEY_LEN]);
        self.buffer.copy_from_slice(&stream[KEY_LEN..]);
        self.used = 0;
    }

    /// Fill `out` with random bytes.
    pub fn fill_bytes(&mut self, out: &mut [u8]) {
        let mut written = 0;
        while written < out.len() {
            if self.used == self.buffer.len() {
                self.refill();
            }
            let available = self.buffer.len() - self.used;
            let take = core::cmp::min(available, out.len() - written);
            out[written..written + take].copy_from_slice(&self.buffer[self.used..self.used + take]);
            self.used += take;
            written += take;
        }
    }

    /// Generate a random `u64`.
    pub fn next_u64(&mut self) -> u64 {
        let mut bytes = [0u8; 8];
        self.fill_bytes(&mut bytes);
        u64::from_le_bytes(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_00_1f() -> [u8; 32] {
        let mut key = [0u8; 32];
        for (index, byte) in key.iter_mut().enumerate() {
            *byte = index as u8;
        }
        key
    }

    #[test]
    fn rfc8439_block_vector() {
        let key = key_00_1f();
        let nonce = [0, 0, 0, 9, 0, 0, 0, 0x4a, 0, 0, 0, 0];
        let output = block(&key, 1, &nonce);
        let expected = [
            0x10, 0xf1, 0xe7, 0xe4, 0xd1, 0x3b, 0x59, 0x15, 0x50, 0x0f, 0xdd, 0x1f, 0xa3, 0x20,
            0x71, 0xc4, 0xc7, 0xd1, 0xf4, 0xc7, 0x33, 0xc0, 0x68, 0x03, 0x04, 0x22, 0xaa, 0x9a,
            0xc3, 0xd4, 0x6c, 0x4e, 0xd2, 0x82, 0x64, 0x46, 0x07, 0x9f, 0xaa, 0x09, 0x14, 0xc2,
            0xd7, 0x05, 0xd9, 0x8b, 0x02, 0xa2, 0xb5, 0x12, 0x9c, 0xd1, 0xde, 0x16, 0x4e, 0xb9,
            0xcb, 0xd0, 0x83, 0xe8, 0xa2, 0x50, 0x3c, 0x4e,
        ];
        assert_eq!(output, expected);
    }

    #[test]
    fn rfc8439_encryption_vector() {
        let key = key_00_1f();
        let nonce = [0, 0, 0, 0, 0, 0, 0, 0x4a, 0, 0, 0, 0];
        let mut plaintext = *b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        apply_keystream(&key, &nonce, 1, &mut plaintext);
        let expected_prefix = [
            0x6e, 0x2e, 0x35, 0x9a, 0x25, 0x68, 0xf9, 0x80, 0x41, 0xba, 0x07, 0x28, 0xdd, 0x0d,
            0x69, 0x81, 0xe9, 0x7e, 0x7a, 0xec, 0x1d, 0x43, 0x60, 0xc2, 0x0a, 0x27, 0xaf, 0xcc,
            0xfd, 0x9f, 0xae, 0x0b, 0xf9, 0x1b, 0x65, 0xc5, 0x52, 0x47, 0x33, 0xab, 0x8f, 0x59,
            0x3d, 0xab, 0xcd, 0x62, 0xb3, 0x57, 0x16, 0x39, 0xd6, 0x24, 0xe6, 0x51, 0x52, 0xab,
            0x8f, 0x53, 0x0c, 0x35, 0x9f, 0x08, 0x61, 0xd8, 0x07, 0xca, 0x0d, 0xbf, 0x50, 0x0d,
            0x6a, 0x61, 0x56, 0xa3, 0x8e, 0x08, 0x8a, 0x22, 0xb6, 0x5e, 0x52, 0xbc, 0x51, 0x4d,
            0x16, 0xcc, 0xf8, 0x06, 0x81, 0x8c, 0xe9, 0x1a, 0xb7, 0x79, 0x37, 0x36, 0x5a, 0xf9,
            0x0b, 0xbf, 0x74, 0xa3, 0x5b, 0xe6, 0xb4, 0x0b, 0x8e, 0xed, 0xf2, 0x78, 0x5e, 0x42,
            0x87, 0x4d,
        ];
        assert_eq!(&plaintext[..expected_prefix.len()], &expected_prefix[..]);
    }

    #[test]
    fn rng_is_deterministic_for_a_seed() {
        let seed = [7u8; 32];
        let mut a = Rng::from_seed(seed);
        let mut b = Rng::from_seed(seed);
        let mut left = [0u8; 96];
        let mut right = [0u8; 96];
        a.fill_bytes(&mut left);
        b.fill_bytes(&mut right);
        assert_eq!(left, right);
    }

    #[test]
    fn refills_do_not_repeat_and_reseeding_changes_the_stream() {
        let mut rng = Rng::from_seed([0x42; 32]);
        let mut previous = [0u8; 32];
        rng.fill_bytes(&mut previous);
        for _ in 0..64 {
            let mut next = [0u8; 32];
            rng.fill_bytes(&mut next);
            assert_ne!(previous, next, "fast-key-erasure repeated a block");
            previous = next;
        }

        let mut before = [0u8; 32];
        rng.fill_bytes(&mut before);
        rng.reseed(&[0xA5; 32]);
        let mut after = [0u8; 32];
        rng.fill_bytes(&mut after);
        assert_ne!(before, after);
    }

    #[test]
    fn partial_fills_match_a_single_large_fill() {
        let seed = [0x11; 32];
        let mut whole = Rng::from_seed(seed);
        let mut split = Rng::from_seed(seed);
        let mut expected = [0u8; 100];
        whole.fill_bytes(&mut expected);
        let mut actual = [0u8; 100];
        split.fill_bytes(&mut actual[..1]);
        split.fill_bytes(&mut actual[1..31]);
        split.fill_bytes(&mut actual[31..]);
        assert_eq!(expected, actual);
    }

    #[test]
    fn zero_length_fill_is_a_no_op() {
        let mut rng = Rng::from_seed([1; 32]);
        let mut empty = [];
        rng.fill_bytes(&mut empty);
        assert_eq!(rng.counter(), 0);
        assert_ne!(rng.next_u64(), 0);
    }

    #[test]
    fn keystream_crosses_block_boundaries() {
        let key = key_00_1f();
        let nonce = [0; 12];
        let mut data = [0u8; 130];
        apply_keystream(&key, &nonce, 0, &mut data);
        let mut expected = [0u8; 130];
        for (index, chunk) in expected.chunks_mut(64).enumerate() {
            let stream = block(&key, index as u32, &nonce);
            chunk.copy_from_slice(&stream[..chunk.len()]);
        }
        assert_eq!(data, expected);
    }
}
