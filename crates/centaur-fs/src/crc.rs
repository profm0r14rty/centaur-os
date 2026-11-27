//! CRC32C (Castagnoli) used by CentaurFS superblocks and Merkle pointers.

const POLYNOMIAL: u32 = 0x82F6_3B78;

/// Compute the CRC32C of `data`.
///
/// The implementation is bit-serial and deliberately small; filesystem images
/// in Phase 7 are measured in megabytes, and a table would add 1 KiB of data
/// for a modest speedup.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in data {
        crc ^= *byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ POLYNOMIAL
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::crc32c;

    #[test]
    fn known_vectors() {
        assert_eq!(crc32c(b""), 0x0000_0000);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b"centaur"), crc32c(b"centaur"));
        assert_ne!(crc32c(b"a"), crc32c(b"b"));
    }

    #[test]
    fn single_bit_changes_are_detected() {
        let mut data = [0u8; 4096];
        for index in [0usize, 1, 17, 2048, 4095] {
            let original = crc32c(&data);
            data[index] ^= 1;
            assert_ne!(crc32c(&data), original);
            data[index] ^= 1;
        }
    }
}
