//! virtio feature negotiation, split virtqueues, and virtio-blk requests.
//!
//! The kernel owns the MMIO and DMA; this crate owns the parts that are easy to
//! get subtly wrong: the 64-bit feature words, the split-ring index arithmetic,
//! descriptor-chain walking with a loop bound, and the virtio-blk request
//! layout. Everything is `no_std`, allocation-free, and host-tested.
//!
//! # Memory ordering
//!
//! Ring publication is an explicit sequence in the kernel:
//!
//! 1. fill descriptors and the data buffer,
//! 2. publish the head index in the available ring,
//! 3. a release fence,
//! 4. ring the notify doorbell.
//!
//! Completion mirrors it: an acquire fence after observing the used index,
//! then read the used element and the device-written status byte. The helpers
//! here expose the index arithmetic; the fences stay next to the MMIO.

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// `VIRTIO_F_VERSION_1`: the device implements the modern (1.0+) transport.
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
/// `VIRTIO_BLK_F_FLUSH`: the device honours a flush request.
pub const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;
/// `VIRTIO_BLK_F_RO`: the device is read-only.
pub const VIRTIO_BLK_F_RO: u64 = 1 << 5;

/// Device status: acknowledge.
pub const STATUS_ACKNOWLEDGE: u8 = 0x01;
/// Device status: driver loaded.
pub const STATUS_DRIVER: u8 = 0x02;
/// Device status: feature negotiation complete.
pub const STATUS_FEATURES_OK: u8 = 0x08;
/// Device status: driver ready.
pub const STATUS_DRIVER_OK: u8 = 0x04;
/// Device status: device needs a reset.
pub const STATUS_NEEDS_RESET: u8 = 0x40;
/// Device status: failed.
pub const STATUS_FAILED: u8 = 0x80;

/// Descriptor flag: the next descriptor continues the chain.
pub const DESC_F_NEXT: u16 = 0x1;
/// Descriptor flag: the device writes this buffer.
pub const DESC_F_WRITE: u16 = 0x2;
/// Descriptor flag: the buffer is an indirect table.
pub const DESC_F_INDIRECT: u16 = 0x4;

/// A 64-bit feature set assembled from the two 32-bit transport words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Features(pub u64);

impl Features {
    /// The low 32-bit word.
    pub const fn low(self) -> u32 {
        self.0 as u32
    }

    /// The high 32-bit word.
    pub const fn high(self) -> u32 {
        (self.0 >> 32) as u32
    }

    /// `true` when `bit` is present.
    pub const fn has(self, bit: u64) -> bool {
        self.0 & bit == bit
    }
}

/// Intersect the device's offered features with what the driver supports.
///
/// VERSION_1 is mandatory for the modern transport; negotiation fails when the
/// device does not offer it, rather than silently falling back to legacy.
pub fn negotiate(device: Features, driver_wanted: Features) -> Option<Features> {
    let agreed = Features(device.0 & driver_wanted.0);
    if !agreed.has(VIRTIO_F_VERSION_1) {
        return None;
    }
    Some(agreed)
}

/// The modern virtqueues are laid out in three separate DMA regions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueLayout {
    /// Queue size (number of descriptors).
    pub size: u16,
    /// Descriptor table length in bytes.
    pub desc_bytes: usize,
    /// Available ring length in bytes (including the unused event word).
    pub avail_bytes: usize,
    /// Used ring length in bytes (including the unused event word).
    pub used_bytes: usize,
}

impl QueueLayout {
    /// Compute the ring lengths for a queue size.
    ///
    /// The size must be a non-zero power of two and no larger than 32768, as
    /// required by the virtio specification.
    pub fn new(size: u16) -> Option<Self> {
        if size == 0 || !size.is_power_of_two() || size > 32768 {
            return None;
        }
        let size = usize::from(size);
        Some(Self {
            size: size as u16,
            desc_bytes: 16 * size,
            avail_bytes: 6 + 2 * size,
            used_bytes: 6 + 8 * size,
        })
    }
}

/// The portable split-virtqueue descriptor (16 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Descriptor {
    /// Physical address of the buffer.
    pub addr: u64,
    /// Buffer length in bytes.
    pub len: u32,
    /// `DESC_F_*` flags.
    pub flags: u16,
    /// Next descriptor when `DESC_F_NEXT` is set.
    pub next: u16,
}

impl Descriptor {
    /// Build a descriptor.
    pub const fn new(addr: u64, len: u32, flags: u16, next: u16) -> Self {
        Self {
            addr,
            len,
            flags,
            next,
        }
    }

    /// `true` when another descriptor follows.
    pub const fn has_next(&self) -> bool {
        self.flags & DESC_F_NEXT != 0
    }

    /// `true` when the device writes the buffer.
    pub const fn is_writable(&self) -> bool {
        self.flags & DESC_F_WRITE != 0
    }
}

/// One used-ring element (8 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct UsedElem {
    /// Head descriptor of the completed chain.
    pub id: u32,
    /// Number of bytes written by the device.
    pub len: u32,
}

/// Walk a descriptor chain without trusting device-controlled links.
///
/// Writes the descriptor indices into `out` and returns the number written. The
/// walk stops at `out.len()`, at a descriptor without `NEXT`, or on a repeated
/// index (which would otherwise loop forever). `None` means the chain was
/// malformed: an index outside the table or a cycle.
pub fn walk_chain(descriptors: &[Descriptor], head: u16, out: &mut [u16]) -> Option<usize> {
    if descriptors.is_empty() || out.is_empty() {
        return None;
    }
    let mut index = head;
    let mut count = 0;
    while count < out.len() {
        if usize::from(index) >= descriptors.len() {
            return None;
        }
        if out[..count].contains(&index) {
            return None;
        }
        out[count] = index;
        count += 1;
        let descriptor = descriptors[usize::from(index)];
        if !descriptor.has_next() {
            return Some(count);
        }
        index = descriptor.next;
    }
    // The chain is longer than the caller's buffer; report the truncation so
    // the caller can treat it as malformed rather than silently accept it.
    None
}

/// The virtio-blk request type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestType {
    /// Read sectors from the device.
    Read,
    /// Write sectors to the device.
    Write,
    /// Flush the device's write cache.
    Flush,
}

impl RequestType {
    /// The on-wire value.
    pub const fn to_u32(self) -> u32 {
        match self {
            RequestType::Read => 0,
            RequestType::Write => 1,
            RequestType::Flush => 4,
        }
    }
}

/// The 16-byte virtio-blk request header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct BlkRequestHeader {
    /// Request type.
    pub type_: u32,
    /// Reserved, must be zero.
    pub reserved: u32,
    /// First 512-byte sector.
    pub sector: u64,
}

impl BlkRequestHeader {
    /// Build a header for `request` starting at `sector`.
    pub const fn new(request: RequestType, sector: u64) -> Self {
        Self {
            type_: request.to_u32(),
            reserved: 0,
            sector: match request {
                RequestType::Flush => 0,
                _ => sector,
            },
        }
    }

    /// Serialise the header into its 16-byte little-endian form.
    pub fn to_bytes(self) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        bytes[0..4].copy_from_slice(&self.type_.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.reserved.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.sector.to_le_bytes());
        bytes
    }
}

/// The virtio-blk status values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlkStatus {
    /// Success.
    Ok,
    /// General I/O error.
    IoError,
    /// Unsupported request.
    Unsupported,
    /// Device needs reset.
    NeedsReset,
    /// Any other value, including the initial 0xFF sentinel.
    Unknown(u8),
}

impl BlkStatus {
    /// Decode the one-byte status field.
    pub const fn from_byte(byte: u8) -> Self {
        match byte {
            0 => BlkStatus::Ok,
            1 => BlkStatus::IoError,
            2 => BlkStatus::Unsupported,
            3 => BlkStatus::NeedsReset,
            other => BlkStatus::Unknown(other),
        }
    }

    /// `true` for a successful completion.
    pub const fn is_ok(self) -> bool {
        matches!(self, BlkStatus::Ok)
    }
}

/// Sector size used by virtio-blk requests.
pub const VIRTIO_BLK_SECTOR_SIZE: u64 = 512;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_one_is_mandatory() {
        let device = Features(VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH);
        let wanted = Features(VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH);
        assert_eq!(negotiate(device, wanted), Some(device));
        assert_eq!(negotiate(Features(0), wanted), None);
        assert_eq!(
            negotiate(Features(VIRTIO_BLK_F_FLUSH), wanted),
            None,
            "a legacy-only device must be rejected"
        );
    }

    #[test]
    fn feature_words_split_correctly() {
        let features = Features(VIRTIO_F_VERSION_1 | 0x5);
        assert_eq!(features.low(), 0x5);
        assert_eq!(features.high(), 1);
        assert!(features.has(VIRTIO_F_VERSION_1));
        assert!(!features.has(VIRTIO_BLK_F_FLUSH));
    }

    #[test]
    fn queue_layout_matches_the_specification() {
        let layout = QueueLayout::new(8).expect("valid queue");
        assert_eq!(layout.desc_bytes, 128);
        assert_eq!(layout.avail_bytes, 22);
        assert_eq!(layout.used_bytes, 70);
        assert_eq!(layout.size, 8);
        assert!(QueueLayout::new(0).is_none());
        assert!(QueueLayout::new(3).is_none());
        assert!(QueueLayout::new(65535).is_none());
        assert!(QueueLayout::new(32768).is_some());
    }

    #[test]
    fn chains_walk_to_the_end_and_reject_cycles() {
        let descriptors = [
            Descriptor::new(0x1000, 16, DESC_F_NEXT, 1),
            Descriptor::new(0x2000, 512, DESC_F_NEXT, 2),
            Descriptor::new(0x3000, 1, DESC_F_WRITE, 0),
        ];
        let mut chain = [0u16; 4];
        assert_eq!(walk_chain(&descriptors, 0, &mut chain), Some(3));
        assert_eq!(&chain[..3], &[0, 1, 2]);

        let cyclic = [
            Descriptor::new(0, 1, DESC_F_NEXT, 1),
            Descriptor::new(0, 1, DESC_F_NEXT, 0),
        ];
        assert_eq!(walk_chain(&cyclic, 0, &mut chain), None);
        assert_eq!(walk_chain(&descriptors, 3, &mut chain), None);
        assert_eq!(walk_chain(&[], 0, &mut chain), None);
    }

    #[test]
    fn chain_that_exceeds_the_output_is_malformed() {
        let descriptors = [
            Descriptor::new(0, 1, DESC_F_NEXT, 1),
            Descriptor::new(0, 1, 0, 0),
        ];
        let mut chain = [0u16; 1];
        assert_eq!(walk_chain(&descriptors, 0, &mut chain), None);
    }

    #[test]
    fn request_header_is_sixteen_little_endian_bytes() {
        let header = BlkRequestHeader::new(RequestType::Write, 0x1122_3344_5566_7788);
        let bytes = header.to_bytes();
        assert_eq!(bytes.len(), 16);
        assert_eq!(
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            1
        );
        assert_eq!(&bytes[4..8], &[0, 0, 0, 0]);
        assert_eq!(&bytes[8..16], &0x1122_3344_5566_7788u64.to_le_bytes());
        let flush = BlkRequestHeader::new(RequestType::Flush, 99).to_bytes();
        assert_eq!(&flush[8..16], &[0; 8]);
        assert_eq!(core::mem::size_of::<BlkRequestHeader>(), 16);
    }

    #[test]
    fn status_bytes_decode_with_unknowns_preserved() {
        assert!(BlkStatus::from_byte(0).is_ok());
        assert_eq!(BlkStatus::from_byte(1), BlkStatus::IoError);
        assert_eq!(BlkStatus::from_byte(2), BlkStatus::Unsupported);
        assert_eq!(BlkStatus::from_byte(3), BlkStatus::NeedsReset);
        assert_eq!(BlkStatus::from_byte(0xFF), BlkStatus::Unknown(0xFF));
    }

    #[test]
    fn descriptor_helpers_report_flags() {
        let descriptor = Descriptor::new(0x1000, 8, DESC_F_NEXT | DESC_F_WRITE, 3);
        assert!(descriptor.has_next());
        assert!(descriptor.is_writable());
        assert_eq!(core::mem::size_of::<Descriptor>(), 16);
        assert_eq!(core::mem::size_of::<UsedElem>(), 8);
    }
}
