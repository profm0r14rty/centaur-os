//! AHCI register fields, command structures, and IDENTIFY decoding.
//!
//! The kernel owns the PCI function, the guarded ABAR mapping, DMA allocations,
//! port state machine, and timeouts. This crate owns everything that can be
//! checked on the host: capability and status bit decoding, the 32-byte command
//! header, the 20-byte host-to-device FIS, PRDT entries, and the two IDENTIFY
//! word banks that decide capacity and sector size.
//!
//! The two formats that are easy to get wrong are encoded here once:
//!
//! - The PRDT data-byte-count field stores `bytes - 1` (Intel AHCI 1.3.1,
//!   section 4.2.1), so a 4 KiB entry is written as `4095`.
//! - IDENTIFY strings store each 16-bit word with its bytes swapped relative to
//!   memory order, which is why the model field is byte-swapped while parsing.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

/// Logical sector size assumed when IDENTIFY does not report otherwise.
pub const SECTOR_SIZE: usize = 512;
/// Stride between port register blocks.
pub const PORT_STRIDE: u64 = 0x80;
/// Offset of the first port register block.
pub const PORT_BASE: u64 = 0x100;

/// Generic host control: host capabilities.
pub const HBA_CAP: u64 = 0x00;
/// Generic host control: global host control.
pub const HBA_GHC: u64 = 0x04;
/// Generic host control: interrupt status.
pub const HBA_IS: u64 = 0x08;
/// Generic host control: ports implemented.
pub const HBA_PI: u64 = 0x0C;

/// Port register: command list base (low).
pub const PORT_CLB: u64 = 0x00;
/// Port register: command list base (high).
pub const PORT_CLBU: u64 = 0x04;
/// Port register: FIS receive base (low).
pub const PORT_FB: u64 = 0x08;
/// Port register: FIS receive base (high).
pub const PORT_FBU: u64 = 0x0C;
/// Port register: interrupt status.
pub const PORT_IS: u64 = 0x10;
/// Port register: interrupt enable.
pub const PORT_IE: u64 = 0x14;
/// Port register: command and status.
pub const PORT_CMD: u64 = 0x18;
/// Port register: task file data.
pub const PORT_TFD: u64 = 0x20;
/// Port register: signature.
pub const PORT_SIG: u64 = 0x24;
/// Port register: SATA status.
pub const PORT_SSTS: u64 = 0x28;
/// Port register: SATA error.
pub const PORT_SERR: u64 = 0x30;
/// Port register: command issue.
pub const PORT_CI: u64 = 0x38;

/// `GHC.AE`: AHCI enable.
pub const GHC_AE: u32 = 1 << 31;
/// `GHC.HR`: HBA reset.
pub const GHC_HR: u32 = 1;
/// `GHC.IE`: global interrupt enable.
pub const GHC_IE: u32 = 1 << 1;

/// `PxCMD.ST`: start processing commands.
pub const PORT_CMD_ST: u32 = 1 << 0;
/// `PxCMD.FRE`: FIS receive enable.
pub const PORT_CMD_FRE: u32 = 1 << 4;
/// `PxCMD.FR`: FIS receive running.
pub const PORT_CMD_FR: u32 = 1 << 14;
/// `PxCMD.CR`: command list running.
pub const PORT_CMD_CR: u32 = 1 << 15;

/// `PxIS.TFES`: task file error.
pub const PORT_IS_TFES: u32 = 1 << 30;
/// `PxIS.DHRS`: device-to-host register FIS.
pub const PORT_IS_DHRS: u32 = 1 << 0;
/// `PxIS.PSS`: PIO setup.
pub const PORT_IS_PSS: u32 = 1 << 1;
/// `PxIS.SDBS`: DMA setup.
pub const PORT_IS_SDBS: u32 = 1 << 3;
/// `PxIS.INFRS`: unknown FIS.
pub const PORT_IS_INFRS: u32 = 1 << 26;

/// `PxTFD.ERR`.
pub const TFD_ERR: u32 = 1 << 0;
/// `PxTFD.DRQ`.
pub const TFD_DRQ: u32 = 1 << 3;
/// `PxTFD.BSY`.
pub const TFD_BSY: u32 = 1 << 7;

/// ATA `IDENTIFY DEVICE`.
pub const ATA_IDENTIFY: u8 = 0xEC;
/// ATA `READ DMA EXT`.
pub const ATA_READ_DMA_EXT: u8 = 0x25;
/// ATA `WRITE DMA EXT`.
pub const ATA_WRITE_DMA_EXT: u8 = 0x35;
/// ATA `FLUSH CACHE EXT`.
pub const ATA_FLUSH_CACHE_EXT: u8 = 0xEA;
/// Register host-to-device FIS type.
pub const FIS_TYPE_REG_H2D: u8 = 0x27;

/// Command list entries per port.
pub const COMMAND_LIST_ENTRIES: usize = 32;
/// Command header size in bytes.
pub const COMMAND_HEADER_SIZE: usize = 32;
/// Offset of the PRDT inside the command table.
pub const COMMAND_TABLE_PRDT_OFFSET: usize = 128;
/// PRDT entry size in bytes.
pub const PRDT_ENTRY_SIZE: usize = 16;
/// Maximum number of PRDT entries this kernel builds for one command.
pub const MAX_PRDT_ENTRIES: usize = 16;
/// Largest byte count a PRDT entry can name (22 bits plus the `-1` encoding).
pub const MAX_PRDT_BYTES: u32 = (1 << 22) - 2;

/// Decoded host capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// Number of implemented ports.
    pub ports: u8,
    /// Number of command slots per port (1..=32).
    pub slots: u8,
    /// Native command queueing is supported.
    pub ncq: bool,
    /// 64-bit addressing is supported.
    pub address_64: bool,
    /// Major revision (CAP bits 19:16).
    pub major: u8,
    /// Minor revision (CAP bits 23:20).
    pub minor: u8,
}

/// Decode `CAP`.
pub const fn decode_capabilities(cap: u32) -> Capabilities {
    Capabilities {
        ports: ((cap & 0x1F) + 1) as u8,
        slots: (((cap >> 8) & 0x1F) + 1) as u8,
        ncq: cap & (1 << 30) != 0,
        address_64: cap & (1 << 31) != 0,
        major: ((cap >> 16) & 0xF) as u8,
        minor: ((cap >> 20) & 0xF) as u8,
    }
}

/// Decoded SATA status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortStatus {
    /// Device detection: `3` means present and link up.
    pub detection: u8,
    /// Interface speed code.
    pub speed: u8,
    /// Interface power management: `1` means active.
    pub power: u8,
}

impl PortStatus {
    /// Whether a device is present and the link is up.
    pub const fn present(self) -> bool {
        self.detection == 3
    }

    /// Whether the link is in the active power state.
    pub const fn active(self) -> bool {
        self.power == 1
    }
}

/// Decode `PxSSTS`.
pub const fn decode_port_status(ssts: u32) -> PortStatus {
    PortStatus {
        detection: (ssts & 0xF) as u8,
        speed: ((ssts >> 4) & 0xF) as u8,
        power: ((ssts >> 8) & 0xF) as u8,
    }
}

/// The device class behind a port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signature {
    /// ATA hard disk or SSD.
    Ata,
    /// ATAPI (usually an optical drive).
    Atapi,
    /// Port multiplier or something this driver does not handle.
    Other,
}

/// Decode `PxSIG`.
pub const fn decode_signature(signature: u32) -> Signature {
    match signature {
        0x0000_0101 => Signature::Ata,
        0xEB14_0101 => Signature::Atapi,
        _ => Signature::Other,
    }
}

/// Decode whether a completed command failed.
///
/// `is` is `PxIS`, `tfd` is `PxTFD` after the command slot cleared.
pub const fn task_file_failed(is: u32, tfd: u32) -> bool {
    is & PORT_IS_TFES != 0 || tfd & (TFD_ERR | TFD_BSY | TFD_DRQ) != 0
}

/// A 32-byte command list header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandHeader {
    /// Transfer direction: `true` for host-to-device (write).
    pub write: bool,
    /// Host-to-device FIS length in dwords (5 for a register FIS).
    pub fis_dwords: u8,
    /// Number of PRDT entries that follow the command FIS.
    pub prdt_entries: u16,
    /// Physical address of the command table (128-byte aligned).
    pub table_physical: u64,
}

impl CommandHeader {
    /// Encode the header.
    ///
    /// The caller must have zeroed the rest of the 32-byte slot and must pass a
    /// 128-byte-aligned `table_physical`.
    pub fn to_bytes(self) -> [u8; COMMAND_HEADER_SIZE] {
        let mut bytes = [0u8; COMMAND_HEADER_SIZE];
        let mut flags = u32::from(self.fis_dwords & 0x1F);
        flags |= u32::from(self.prdt_entries) << 16;
        if self.write {
            flags |= 1 << 6;
        }
        bytes[0..4].copy_from_slice(&flags.to_le_bytes());
        // DW1 (PRDBC) is written by the controller on completion.
        bytes[8..12].copy_from_slice(&(self.table_physical as u32).to_le_bytes());
        bytes[12..16].copy_from_slice(&((self.table_physical >> 32) as u32).to_le_bytes());
        bytes
    }
}

/// A host-to-device register FIS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct H2dFis {
    /// ATA command byte.
    pub command: u8,
    /// Feature register (low).
    pub feature: u8,
    /// Logical block address.
    pub lba: u64,
    /// Sector count.
    pub count: u16,
    /// Device/head register.
    pub device: u8,
}

impl H2dFis {
    /// `READ DMA EXT` for `count` sectors at `lba` (48-bit).
    pub const fn read_dma_ext(lba: u64, count: u16) -> Self {
        Self {
            command: ATA_READ_DMA_EXT,
            feature: 0,
            lba,
            count,
            device: 0x40,
        }
    }

    /// `WRITE DMA EXT` for `count` sectors at `lba` (48-bit).
    pub const fn write_dma_ext(lba: u64, count: u16) -> Self {
        Self {
            command: ATA_WRITE_DMA_EXT,
            feature: 0,
            lba,
            count,
            device: 0x40,
        }
    }

    /// `IDENTIFY DEVICE`.
    pub const fn identify() -> Self {
        Self {
            command: ATA_IDENTIFY,
            feature: 0,
            lba: 0,
            count: 0,
            device: 0,
        }
    }

    /// `FLUSH CACHE EXT`.
    pub const fn flush_cache_ext() -> Self {
        Self {
            command: ATA_FLUSH_CACHE_EXT,
            feature: 0,
            lba: 0,
            count: 0,
            device: 0x40,
        }
    }

    /// Encode the 20-byte FIS.
    pub fn to_bytes(self) -> [u8; 20] {
        let mut bytes = [0u8; 20];
        bytes[0] = FIS_TYPE_REG_H2D;
        bytes[1] = 0x80; // C: host to device
        bytes[2] = self.command;
        bytes[3] = self.feature;
        bytes[4..7].copy_from_slice(&(self.lba as u32).to_le_bytes()[..3]);
        bytes[7] = self.device;
        bytes[8..11].copy_from_slice(&((self.lba >> 24) as u32).to_le_bytes()[..3]);
        bytes[12..14].copy_from_slice(&self.count.to_le_bytes());
        bytes
    }
}

/// One physical region descriptor table entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrdtEntry {
    /// Physical address of the segment.
    pub base: u64,
    /// Byte count, 2..=4 MiB and even.
    pub bytes: u32,
    /// Raise an interrupt when this entry completes.
    pub interrupt: bool,
}

impl PrdtEntry {
    /// Encode the entry.
    pub fn to_bytes(self) -> [u8; PRDT_ENTRY_SIZE] {
        let mut bytes = [0u8; PRDT_ENTRY_SIZE];
        bytes[0..8].copy_from_slice(&self.base.to_le_bytes());
        let mut count = self.bytes.saturating_sub(1);
        if self.interrupt {
            count |= 1 << 31;
        }
        bytes[12..16].copy_from_slice(&count.to_le_bytes());
        bytes
    }
}

/// Build a PRDT into `out` from `(physical, bytes)` segments.
///
/// Returns the number of entries written, or `None` when a segment is empty,
/// odd, too large, the output is too small, or the segment count exceeds
/// [`MAX_PRDT_ENTRIES`]. The interrupt-on-completion bit is set on the last
/// entry only.
pub fn build_prdt(segments: &[(u64, u32)], out: &mut [u8]) -> Option<usize> {
    if segments.is_empty() || segments.len() > MAX_PRDT_ENTRIES {
        return None;
    }
    let needed = segments.len() * PRDT_ENTRY_SIZE;
    if out.len() < needed {
        return None;
    }
    out[..needed].fill(0);
    for (index, &(base, bytes)) in segments.iter().enumerate() {
        if !(2..=MAX_PRDT_BYTES).contains(&bytes) || bytes % 2 != 0 {
            return None;
        }
        let entry = PrdtEntry {
            base,
            bytes,
            interrupt: index + 1 == segments.len(),
        };
        let at = index * PRDT_ENTRY_SIZE;
        out[at..at + PRDT_ENTRY_SIZE].copy_from_slice(&entry.to_bytes());
    }
    Some(segments.len())
}

/// The fields of an `IDENTIFY DEVICE` page that the driver needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identify {
    /// 48-bit LBA addressing is supported.
    pub lba48: bool,
    /// Addressable logical sectors.
    pub sectors: u64,
    /// Model string in human order, padded with spaces/NULs.
    pub model: [u8; 40],
    /// Logical sector size in bytes (512 or 4096).
    pub logical_sector_size: u32,
}

/// Parse the 512-byte `IDENTIFY DEVICE` response.
///
/// Returns `None` for a short page, a non-ATA signature in word 0, or a device
/// that reports zero sectors.
pub fn parse_identify(bytes: &[u8]) -> Option<Identify> {
    if bytes.len() < 512 {
        return None;
    }
    let word =
        |index: usize| -> u16 { u16::from_le_bytes([bytes[index * 2], bytes[index * 2 + 1]]) };
    // Word 0 is the general configuration; bit 15 clear means ATA (not ATAPI).
    if word(0) & 0x8000 != 0 {
        return None;
    }
    let lba48 = word(83) & (1 << 10) != 0;
    let sectors28 = u64::from(word(60)) | (u64::from(word(61)) << 16);
    let sectors48 = u64::from(word(100))
        | (u64::from(word(101)) << 16)
        | (u64::from(word(102)) << 32)
        | (u64::from(word(103)) << 48);
    let sectors = if lba48 && sectors48 != 0 {
        sectors48
    } else {
        sectors28
    };
    if sectors == 0 {
        return None;
    }

    let mut model = [0u8; 40];
    for index in 0..20 {
        let value = word(27 + index);
        model[index * 2] = (value >> 8) as u8;
        model[index * 2 + 1] = value as u8;
    }

    let logical_sector_size = logical_sector_size(&word);
    Some(Identify {
        lba48,
        sectors,
        model,
        logical_sector_size,
    })
}

fn logical_sector_size(word: &impl Fn(usize) -> u16) -> u32 {
    let explicit = u32::from(word(117)) | (u32::from(word(118)) << 16);
    if explicit != 0 {
        // Words 117..118 report the size in 16-bit words.
        explicit.saturating_mul(2)
    } else if word(106) & (1 << 12) != 0 {
        4096
    } else {
        SECTOR_SIZE as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_decode_ports_slots_and_flags() {
        let cap = 0x8000_0000 | (1 << 30) | (2 << 20) | (3 << 16) | (31 << 8) | 5;
        let caps = decode_capabilities(cap);
        assert_eq!(caps.ports, 6);
        assert_eq!(caps.slots, 32);
        assert!(caps.ncq);
        assert!(caps.address_64);
        assert_eq!(caps.major, 3);
        assert_eq!(caps.minor, 2);

        let caps = decode_capabilities(0);
        assert_eq!(caps.ports, 1);
        assert_eq!(caps.slots, 1);
        assert!(!caps.ncq);
    }

    #[test]
    fn port_status_and_signature_decode() {
        let status = decode_port_status(0x123);
        assert!(status.present());
        assert_eq!(status.speed, 2);
        assert_eq!(status.power, 1);
        assert!(!decode_port_status(0x100).present());
        assert_eq!(decode_signature(0x101), Signature::Ata);
        assert_eq!(decode_signature(0xEB14_0101), Signature::Atapi);
        assert_eq!(decode_signature(0), Signature::Other);
    }

    #[test]
    fn task_file_failure_is_latched_from_either_register() {
        assert!(task_file_failed(PORT_IS_TFES, 0));
        assert!(task_file_failed(0, TFD_ERR));
        assert!(task_file_failed(0, TFD_BSY));
        assert!(task_file_failed(0, TFD_DRQ));
        assert!(!task_file_failed(0, 0x50));
    }

    #[test]
    fn command_header_sets_direction_length_and_table() {
        let header = CommandHeader {
            write: true,
            fis_dwords: 5,
            prdt_entries: 2,
            table_physical: 0x1_2345_6000,
        };
        let bytes = header.to_bytes();
        let flags = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        assert_eq!(flags & 0x1F, 5);
        assert_ne!(flags & (1 << 6), 0);
        assert_eq!(flags >> 16, 2);
        assert_eq!(
            u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            0x2345_6000
        );
        assert_eq!(
            u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            1
        );
    }

    #[test]
    fn fis_encodes_a_48_bit_lba() {
        let fis = H2dFis::read_dma_ext(0x1234_5678_9ABC, 8).to_bytes();
        assert_eq!(fis[0], FIS_TYPE_REG_H2D);
        assert_eq!(fis[1], 0x80);
        assert_eq!(fis[2], ATA_READ_DMA_EXT);
        assert_eq!(&fis[4..7], &[0xBC, 0x9A, 0x78]);
        assert_eq!(fis[7], 0x40);
        assert_eq!(&fis[8..11], &[0x56, 0x34, 0x12]);
        assert_eq!(&fis[12..14], &[8, 0]);

        let identify = H2dFis::identify().to_bytes();
        assert_eq!(identify[2], ATA_IDENTIFY);
        assert_eq!(identify[7], 0);
        let flush = H2dFis::flush_cache_ext().to_bytes();
        assert_eq!(flush[2], ATA_FLUSH_CACHE_EXT);
    }

    #[test]
    fn prdt_encodes_bytes_minus_one_and_interrupt() {
        let entry = PrdtEntry {
            base: 0x1_0000,
            bytes: 4096,
            interrupt: true,
        };
        let bytes = entry.to_bytes();
        assert_eq!(
            u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            4095 | (1 << 31)
        );

        let mut out = [0u8; 32];
        let entries = build_prdt(&[(0x1000, 512), (0x2000, 4096)], &mut out).expect("two entries");
        assert_eq!(entries, 2);
        let second = u32::from_le_bytes([out[28], out[29], out[30], out[31]]);
        assert_eq!(second, 4095 | (1 << 31));
        let first = u32::from_le_bytes([out[12], out[13], out[14], out[15]]);
        assert_eq!(first, 511);
    }

    #[test]
    fn prdt_rejects_impossible_segments() {
        let mut out = [0u8; 64];
        assert_eq!(build_prdt(&[], &mut out), None);
        assert_eq!(build_prdt(&[(0, 0)], &mut out), None);
        assert_eq!(build_prdt(&[(0, 511)], &mut out), None);
        assert_eq!(build_prdt(&[(0, MAX_PRDT_BYTES + 2)], &mut out), None);
        let too_many = [(0u64, 512u32); MAX_PRDT_ENTRIES + 1];
        assert_eq!(build_prdt(&too_many, &mut out), None);
        assert_eq!(build_prdt(&[(0, 512)], &mut [0u8; 15]), None);
    }

    fn identify_page() -> [u8; 512] {
        let mut bytes = [0u8; 512];
        let mut put = |word: usize, value: u16| {
            bytes[word * 2..word * 2 + 2].copy_from_slice(&value.to_le_bytes());
        };
        put(0, 0x0040); // fixed device, not ATAPI
        put(60, 0x1234); // 28-bit sectors low
        put(61, 0x0001);
        put(83, 1 << 10); // LBA48
        put(100, 0x0000);
        put(101, 0x0002);
        put(102, 0);
        put(103, 0);
        // Model "CenTaur Disk" in the byte-swapped IDENTIFY order.
        let model = b"CenTaur Disk                            ";
        for index in 0..20 {
            let high = model[index * 2];
            let low = model[index * 2 + 1];
            put(27 + index, u16::from_be_bytes([high, low]));
        }
        bytes
    }

    #[test]
    fn identify_prefers_the_48_bit_count_and_swaps_strings() {
        let identify = parse_identify(&identify_page()).expect("valid identify");
        assert!(identify.lba48);
        assert_eq!(identify.sectors, 0x0000_0000_0002_0000);
        assert_eq!(&identify.model[..12], b"CenTaur Disk");
        assert_eq!(identify.logical_sector_size, 512);
    }

    #[test]
    fn identify_falls_back_to_the_28_bit_count() {
        let mut page = identify_page();
        page[83 * 2..83 * 2 + 2].copy_from_slice(&0u16.to_le_bytes());
        let identify = parse_identify(&page).expect("valid identify");
        assert!(!identify.lba48);
        assert_eq!(identify.sectors, 0x0001_1234);
    }

    #[test]
    fn identify_detects_a_4k_logical_sector() {
        let mut page = identify_page();
        page[117 * 2..117 * 2 + 2].copy_from_slice(&2048u16.to_le_bytes());
        let identify = parse_identify(&page).expect("valid identify");
        assert_eq!(identify.logical_sector_size, 4096);
    }

    #[test]
    fn identify_rejects_short_atapi_and_empty_pages() {
        assert_eq!(parse_identify(&[0u8; 511]), None);
        let mut page = identify_page();
        page[0..2].copy_from_slice(&0x8000u16.to_le_bytes());
        assert_eq!(parse_identify(&page), None);
        let mut page = identify_page();
        page[83 * 2..83 * 2 + 2].copy_from_slice(&0u16.to_le_bytes());
        page[60 * 2..60 * 2 + 2].copy_from_slice(&0u16.to_le_bytes());
        page[61 * 2..61 * 2 + 2].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(parse_identify(&page), None);
    }
}
