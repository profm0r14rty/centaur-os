//! The 16-byte completion queue entry codec.

/// Completion flag: the completion was counted as overflow.
pub const CQE_OVERFLOW: u32 = 1;

/// One completion queue entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cqe {
    /// Copied from the submission entry.
    pub user_data: u64,
    /// Byte count, zero, or a negative `errno`.
    pub result: i32,
    /// [`CQE_OVERFLOW`] or zero.
    pub flags: u32,
}

impl Cqe {
    /// Encode into the 16-byte wire form.
    pub fn encode(&self) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        bytes[0..8].copy_from_slice(&self.user_data.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.result.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.flags.to_le_bytes());
        bytes
    }

    /// Decode from the 16-byte wire form.
    pub fn decode(bytes: &[u8; 16]) -> Self {
        Self {
            user_data: u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes")),
            result: i32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes")),
            flags: u32::from_le_bytes(bytes[12..16].try_into().expect("4 bytes")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let cqe = Cqe {
            user_data: 42,
            result: -9,
            flags: 0,
        };
        assert_eq!(Cqe::decode(&cqe.encode()), cqe);
    }
}
