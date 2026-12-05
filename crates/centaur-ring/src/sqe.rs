//! The 64-byte submission queue entry codec.
//!
//! Fields are explicit little-endian at fixed offsets. The kernel decodes from
//! a private byte array, so an SQE that changes in user memory after the copy
//! cannot affect execution.

/// Arithmetic request with no side effects.
pub const OP_NOP: u8 = 0;
/// Read from a file or VMO into a user buffer.
pub const OP_READ: u8 = 1;
/// Write a user buffer to a file or VMO.
pub const OP_WRITE: u8 = 2;
/// Send a channel message.
pub const OP_CHANNEL_SEND: u8 = 3;
/// Receive a channel message.
pub const OP_CHANNEL_RECV: u8 = 4;
/// Sleep for `offset` nanoseconds.
pub const OP_TIMEOUT: u8 = 5;
/// Futex-style wait.
pub const OP_FUTEX_WAIT: u8 = 6;
/// Wait for a signal object.
pub const OP_WAIT_SIGNAL: u8 = 7;
/// Connect a TCP socket.
pub const OP_SOCKET_CONNECT: u8 = 8;
/// Accept a TCP connection.
pub const OP_SOCKET_ACCEPT: u8 = 9;
/// Send on a TCP socket.
pub const OP_SOCKET_SEND: u8 = 10;
/// Receive from a TCP socket.
pub const OP_SOCKET_RECV: u8 = 11;
/// Cancel pending operations by `user_data`.
pub const OP_CANCEL: u8 = 12;
/// Arm a deadline for the rest of a linked chain.
pub const OP_LINK_TIMEOUT: u8 = 13;

/// `buf_index` value meaning "use `addr` / `len` directly".
pub const BUF_NONE: u16 = u16::MAX;

/// The next submission entry is a linked successor.
pub const SQE_F_LINK: u8 = 1 << 0;
/// `handle` is an index into the ring's registered-file table.
pub const SQE_F_FIXED_FILE: u8 = 1 << 7;
/// Every flag bit the kernel understands.
pub const SQE_FLAG_MASK: u8 = SQE_F_LINK | SQE_F_FIXED_FILE;

/// One submission queue entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sqe {
    /// Operation code.
    pub opcode: u8,
    /// Operation-specific flags (channel handle count in bits 8..11).
    pub flags: u8,
    /// Reserved, must be zero.
    pub reserved: u16,
    /// Index into the ring's registered buffers, or [`BUF_NONE`].
    pub buf_index: u16,
    /// Number of handles for channel operations.
    pub handle_count: u8,
    /// Reserved, must be zero.
    pub reserved2: u8,
    /// Returned verbatim in the CQE.
    pub user_data: u64,
    /// Capability handle for operations that need one.
    pub handle: u64,
    /// User buffer address or futex address.
    pub addr: u64,
    /// Buffer length or expected futex value.
    pub len: u32,
    /// Reserved, must be zero.
    pub reserved3: u32,
    /// File offset, timeout, or handle-array pointer.
    pub offset: u64,
    /// Reserved, must be zero.
    pub reserved4: [u8; 16],
}

impl Sqe {
    /// Encode into the 64-byte wire form.
    pub fn encode(&self) -> [u8; 64] {
        let mut bytes = [0u8; 64];
        bytes[0] = self.opcode;
        bytes[1] = self.flags;
        bytes[2..4].copy_from_slice(&self.reserved.to_le_bytes());
        bytes[4..6].copy_from_slice(&self.buf_index.to_le_bytes());
        bytes[6] = self.handle_count;
        bytes[7] = self.reserved2;
        bytes[8..16].copy_from_slice(&self.user_data.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.handle.to_le_bytes());
        bytes[24..32].copy_from_slice(&self.addr.to_le_bytes());
        bytes[32..36].copy_from_slice(&self.len.to_le_bytes());
        bytes[36..40].copy_from_slice(&self.reserved3.to_le_bytes());
        bytes[40..48].copy_from_slice(&self.offset.to_le_bytes());
        bytes[48..64].copy_from_slice(&self.reserved4);
        bytes
    }

    /// Decode from the 64-byte wire form.
    pub fn decode(bytes: &[u8; 64]) -> Self {
        let mut reserved4 = [0u8; 16];
        reserved4.copy_from_slice(&bytes[48..64]);
        Self {
            opcode: bytes[0],
            flags: bytes[1],
            reserved: u16::from_le_bytes([bytes[2], bytes[3]]),
            buf_index: u16::from_le_bytes([bytes[4], bytes[5]]),
            handle_count: bytes[6],
            reserved2: bytes[7],
            user_data: u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes")),
            handle: u64::from_le_bytes(bytes[16..24].try_into().expect("8 bytes")),
            addr: u64::from_le_bytes(bytes[24..32].try_into().expect("8 bytes")),
            len: u32::from_le_bytes(bytes[32..36].try_into().expect("4 bytes")),
            reserved3: u32::from_le_bytes(bytes[36..40].try_into().expect("4 bytes")),
            offset: u64::from_le_bytes(bytes[40..48].try_into().expect("8 bytes")),
            reserved4,
        }
    }

    /// Whether the reserved fields, flag bits, and opcode are valid.
    pub fn is_well_formed(&self) -> bool {
        self.reserved == 0
            && self.reserved2 == 0
            && self.reserved3 == 0
            && self.reserved4 == [0u8; 16]
            && self.flags & !SQE_FLAG_MASK == 0
            && self.opcode <= OP_LINK_TIMEOUT
    }

    /// Whether this entry links to the next one in the batch.
    pub const fn links(&self) -> bool {
        self.flags & SQE_F_LINK != 0
    }

    /// Whether `handle` is an index into the registered-file table.
    pub const fn fixed_file(&self) -> bool {
        self.flags & SQE_F_FIXED_FILE != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Sqe {
        Sqe {
            opcode: OP_CHANNEL_SEND,
            flags: SQE_F_LINK,
            buf_index: 3,
            handle_count: 2,
            user_data: 0x1122_3344_5566_7788,
            handle: 0x99AA_BBCC_DDEE_FF00,
            addr: 0x1234_5678,
            len: 4096,
            offset: 0xDEAD_BEEF,
            ..Default::default()
        }
    }

    #[test]
    fn round_trips() {
        let sqe = sample();
        assert_eq!(Sqe::decode(&sqe.encode()), sqe);
        assert!(sqe.is_well_formed());
    }

    #[test]
    fn decoded_entry_is_detached_from_the_source() {
        // This is the ring's TOCTOU property: the kernel copies the 64 bytes
        // once and decodes that private array. Mutating the original bytes
        // afterwards cannot change the validated handle, address, or length.
        let mut bytes = sample().encode();
        let decoded = Sqe::decode(&bytes);
        let original = decoded;
        bytes[16..24].copy_from_slice(&0xFFFF_FFFF_FFFF_FFFFu64.to_le_bytes());
        bytes[24..32].copy_from_slice(&0x1000u64.to_le_bytes());
        bytes[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(decoded, original);
        assert_ne!(Sqe::decode(&bytes), original);
    }

    #[test]
    fn reserved_bits_are_rejected() {
        let mut sqe = sample();
        sqe.reserved = 1;
        assert!(!sqe.is_well_formed());
        sqe.reserved = 0;
        sqe.opcode = 200;
        assert!(!sqe.is_well_formed());
        sqe.opcode = OP_LINK_TIMEOUT;
        assert!(sqe.is_well_formed());
        sqe.flags = 1 << 1;
        assert!(!sqe.is_well_formed());
        sqe.flags = SQE_F_FIXED_FILE;
        assert!(sqe.is_well_formed());
    }

    #[test]
    fn link_and_fixed_file_flags_are_independent() {
        let mut sqe = sample();
        assert!(sqe.links());
        assert!(!sqe.fixed_file());
        sqe.flags = SQE_F_FIXED_FILE;
        assert!(!sqe.links());
        assert!(sqe.fixed_file());
        sqe.flags = SQE_F_LINK | SQE_F_FIXED_FILE;
        assert!(sqe.links() && sqe.fixed_file());
        assert!(sqe.is_well_formed());
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
        #[test]
        fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(0u8..=255, 64..=64)) {
            let mut fixed = [0u8; 64];
            fixed.copy_from_slice(&bytes);
            let sqe = Sqe::decode(&fixed);
            let _ = sqe.is_well_formed();
        }
    }
}
