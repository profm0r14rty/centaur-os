//! NVMe command encoding and data-structure parsing.
//!
//! The controller registers, doorbells, queue memory, and interrupts are
//! kernel glue. This crate owns the 64-byte command layout, completion status
//! decoding, PRP (Physical Region Page) planning, and the two identify pages,
//! all of which are easy to encode incorrectly and straightforward to test.
//!
//! See `docs/src/drivers.md` for the controller initialisation sequence.

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Controller register: capabilities (64-bit).
pub const REG_CAP: u64 = 0x00;
/// Controller register: version.
pub const REG_VERSION: u64 = 0x08;
/// Controller register: interrupt mask set.
pub const REG_INTMS: u64 = 0x0C;
/// Controller register: interrupt mask clear.
pub const REG_INTMC: u64 = 0x10;
/// Controller register: configuration.
pub const REG_CC: u64 = 0x14;
/// Controller register: controller status.
pub const REG_CSTS: u64 = 0x1C;
/// Controller register: admin queue attributes.
pub const REG_AQA: u64 = 0x24;
/// Controller register: admin submission queue base.
pub const REG_ASQ: u64 = 0x28;
/// Controller register: admin completion queue base.
pub const REG_ACQ: u64 = 0x30;
/// First doorbell register.
pub const REG_DOORBELLS: u64 = 0x1000;

/// `CC.EN`: enable the controller.
pub const CC_ENABLE: u32 = 1 << 0;
/// `CC.CSS` field shift (command sets).
pub const CC_CSS_SHIFT: u32 = 4;
/// `CC.MPS` field shift (memory page size).
pub const CC_MPS_SHIFT: u32 = 7;
/// `CC.IOSQES` field shift (I/O submission queue entry size, log2).
pub const CC_IOSQES_SHIFT: u32 = 16;
/// `CC.IOCQES` field shift (I/O completion queue entry size, log2).
pub const CC_IOCQES_SHIFT: u32 = 20;
/// `CSTS.RDY`: the controller is ready.
pub const CSTS_READY: u32 = 1 << 0;
/// `CSTS.CFS`: a controller fatal status is latched.
pub const CSTS_FATAL: u32 = 1 << 1;

/// Admin command opcode: create I/O completion queue.
pub const ADMIN_CREATE_CQ: u8 = 0x05;
/// Admin command opcode: create I/O submission queue.
pub const ADMIN_CREATE_SQ: u8 = 0x01;
/// Admin command opcode: delete I/O submission queue.
pub const ADMIN_DELETE_SQ: u8 = 0x00;
/// Admin command opcode: delete I/O completion queue.
pub const ADMIN_DELETE_CQ: u8 = 0x04;
/// Admin command opcode: identify.
pub const ADMIN_IDENTIFY: u8 = 0x06;
/// NVM command opcode: read.
pub const NVM_READ: u8 = 0x02;
/// NVM command opcode: write.
pub const NVM_WRITE: u8 = 0x01;
/// NVM command opcode: flush.
pub const NVM_FLUSH: u8 = 0x00;

/// Identify CNS value: namespace structure.
pub const CNS_NAMESPACE: u32 = 0;
/// Identify CNS value: controller structure.
pub const CNS_CONTROLLER: u32 = 1;

/// Submission queue entry size in bytes.
pub const COMMAND_SIZE: usize = 64;
/// Completion queue entry size in bytes.
pub const COMPLETION_SIZE: usize = 16;
/// Power-on default memory page size.
pub const DEFAULT_PAGE_SIZE: u64 = 4096;

/// Offset of a queue doorbell.
///
/// Submission queues use the even doorbell (tail index) and completion queues
/// the odd doorbell (head index); the stride is `4 << DSTRD`.
pub fn doorbell_offset(queue_id: u16, completion: bool, dstrd: u32) -> Option<u64> {
    if dstrd > 15 {
        return None;
    }
    let index = u64::from(queue_id) * 2 + u64::from(completion);
    REG_DOORBELLS.checked_add(index.checked_mul(4u64 << dstrd)?)
}

/// Build the `CC` register image for the NVM command set.
pub const fn controller_configuration(iosqes: u8, iocqes: u8) -> u32 {
    CC_ENABLE
        | (0 << CC_CSS_SHIFT)
        | (0 << CC_MPS_SHIFT)
        | ((iosqes as u32) << CC_IOSQES_SHIFT)
        | ((iocqes as u32) << CC_IOCQES_SHIFT)
}

/// A 64-byte NVMe submission queue entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Command {
    /// The sixteen command dwords.
    pub dwords: [u32; 16],
}

impl Command {
    /// An all-zero command with `opcode` and command id.
    pub const fn new(opcode: u8, cid: u16) -> Self {
        let mut dwords = [0u32; 16];
        dwords[0] = (opcode as u32) | ((cid as u32) << 16);
        Self { dwords }
    }

    /// Identify controller or namespace data.
    pub const fn identify(cid: u16, nsid: u32, cns: u32) -> Self {
        let mut command = Self::new(ADMIN_IDENTIFY, cid);
        command.dwords[1] = nsid;
        command.dwords[10] = cns;
        command
    }

    /// Create an I/O completion queue.
    ///
    /// `size` is the number of entries; the command encodes `size - 1`.
    pub const fn create_cq(cid: u16, queue_id: u16, size: u16, vector: u16) -> Self {
        let mut command = Self::new(ADMIN_CREATE_CQ, cid);
        command.dwords[10] = (queue_id as u32) | (((size - 1) as u32) << 16);
        command.dwords[11] = 1 | (1 << 1) | ((vector as u32) << 16); // PC = 1, IEN = 1
        command
    }

    /// Create an I/O submission queue bound to `cqid`.
    pub const fn create_sq(cid: u16, queue_id: u16, size: u16, cqid: u16) -> Self {
        let mut command = Self::new(ADMIN_CREATE_SQ, cid);
        command.dwords[10] = (queue_id as u32) | (((size - 1) as u32) << 16);
        command.dwords[11] = 1 | ((cqid as u32) << 16); // PC = 1
        command
    }

    /// Delete a submission or completion queue.
    pub const fn delete_queue(cid: u16, opcode: u8, queue_id: u16) -> Self {
        let mut command = Self::new(opcode, cid);
        command.dwords[10] = queue_id as u32;
        command
    }

    /// A read command for `nlb` logical blocks starting at `slba`.
    pub const fn read(cid: u16, nsid: u32, slba: u64, nlb: u16) -> Self {
        Self::data_transfer(NVM_READ, cid, nsid, slba, nlb)
    }

    /// A write command for `nlb` logical blocks starting at `slba`.
    pub const fn write(cid: u16, nsid: u32, slba: u64, nlb: u16) -> Self {
        Self::data_transfer(NVM_WRITE, cid, nsid, slba, nlb)
    }

    const fn data_transfer(opcode: u8, cid: u16, nsid: u32, slba: u64, nlb: u16) -> Self {
        let mut command = Self::new(opcode, cid);
        command.dwords[1] = nsid;
        command.dwords[10] = slba as u32;
        command.dwords[11] = (slba >> 32) as u32;
        command.dwords[12] = nlb as u32;
        command
    }

    /// A flush command for all volatile write caches of `nsid`.
    pub const fn flush(cid: u16, nsid: u32) -> Self {
        let mut command = Self::new(NVM_FLUSH, cid);
        command.dwords[1] = nsid;
        command
    }

    /// Install the two PRP entries.
    pub fn set_prps(&mut self, prp1: u64, prp2: u64) {
        self.dwords[6] = prp1 as u32;
        self.dwords[7] = (prp1 >> 32) as u32;
        self.dwords[8] = prp2 as u32;
        self.dwords[9] = (prp2 >> 32) as u32;
    }

    /// Serialise to the 64 bytes written into the submission queue.
    pub fn to_bytes(self) -> [u8; COMMAND_SIZE] {
        let mut bytes = [0u8; COMMAND_SIZE];
        for (index, dword) in self.dwords.iter().enumerate() {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&dword.to_le_bytes());
        }
        bytes
    }
}

/// A decoded 16-byte completion queue entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Completion {
    /// Command-specific result.
    pub result: u32,
    /// Submission queue head pointer.
    pub sq_head: u16,
    /// Submission queue identifier.
    pub sq_id: u16,
    /// Command identifier echoed from the submission.
    pub cid: u16,
    /// Phase tag.
    pub phase: bool,
    /// Status field (zero is success).
    pub status: u16,
    /// Do-not-retry bit.
    pub do_not_retry: bool,
}

impl Completion {
    /// Decode a completion entry from its four dwords.
    pub const fn from_dwords(dwords: [u32; 4]) -> Self {
        Self {
            result: dwords[0],
            sq_head: dwords[2] as u16,
            sq_id: (dwords[2] >> 16) as u16,
            cid: dwords[3] as u16,
            phase: (dwords[3] >> 16) & 1 != 0,
            status: ((dwords[3] >> 17) & 0x3FFF) as u16,
            do_not_retry: dwords[3] >> 31 != 0,
        }
    }

    /// Decode a completion entry from its 16-byte on-wire form.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < COMPLETION_SIZE {
            return None;
        }
        let mut dwords = [0u32; 4];
        for (index, dword) in dwords.iter_mut().enumerate() {
            let at = index * 4;
            *dword = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        }
        Some(Self::from_dwords(dwords))
    }

    /// `true` when the command succeeded.
    pub const fn success(&self) -> bool {
        self.status == 0
    }
}

/// The PRP plan for one command buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrpPlan {
    /// Always the buffer address.
    pub prp1: u64,
    /// PRP2 for a two-page transfer (the second page address), or zero when
    /// the caller must supply a PRP-list address.
    pub prp2: u64,
    /// Number of entries the caller must write into the PRP list page.
    pub list_entries: usize,
}

impl PrpPlan {
    /// `true` when PRP2 must point at a PRP list.
    pub const fn needs_list(&self) -> bool {
        self.list_entries > 0
    }
}

/// Plan the PRPs for a buffer that may span pages.
///
/// PRP1 is the buffer address. When the buffer crosses a page boundary, the
/// caller allocates one page for a PRP list, points PRP2 at it, and fills it
/// with [`fill_prp_list`]. A buffer larger than a page plus 512 list entries
/// (2 MiB with 4 KiB pages) needs a two-level list and is rejected.
pub fn plan_prps(address: u64, length: usize, page_size: u64) -> Option<PrpPlan> {
    if length == 0 || !page_size.is_power_of_two() || page_size < 4096 {
        return None;
    }
    let offset = address % page_size;
    let within_first_page = page_size - offset;
    if (length as u64) <= within_first_page {
        return Some(PrpPlan {
            prp1: address,
            prp2: 0,
            list_entries: 0,
        });
    }
    let first_page = address / page_size;
    let second_page = first_page.checked_add(1)?.checked_mul(page_size)?;
    let total = offset
        .checked_add(length as u64)?
        .checked_add(page_size - 1)?;
    let pages = total / page_size;
    if pages <= 2 {
        // Two pages (or a partial second page): PRP2 is the second page
        // address, not a list pointer.
        return Some(PrpPlan {
            prp1: address,
            prp2: second_page,
            list_entries: 0,
        });
    }
    let entries = pages.checked_sub(1)?;
    if entries > (page_size / 8) {
        return None;
    }
    Some(PrpPlan {
        prp1: address,
        prp2: 0,
        list_entries: entries as usize,
    })
}

/// Fill `list` with the page addresses following the first page.
///
/// Returns the number of entries written. The list must have room for the
/// plan's `list_entries`; a short list fails rather than issuing a command with
/// missing page addresses.
pub fn fill_prp_list(
    list: &mut [u64],
    address: u64,
    length: usize,
    page_size: u64,
) -> Option<usize> {
    let plan = plan_prps(address, length, page_size)?;
    if plan.list_entries == 0 {
        return Some(0);
    }
    if list.len() < plan.list_entries {
        return None;
    }
    let first_page = address / page_size;
    for (index, entry) in list.iter_mut().take(plan.list_entries).enumerate() {
        *entry = first_page
            .checked_add(index as u64 + 1)?
            .checked_mul(page_size)?;
    }
    Some(plan.list_entries)
}

/// The controller fields read from the identify-controller page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerInfo {
    /// Maximum data transfer size exponent (`2^mdts * 4096` bytes).
    pub mdts: u8,
    /// Controller identifier.
    pub cntlid: u16,
    /// NVM Express version (`major << 16 | minor << 8 | tertiary`).
    pub version: u32,
}

/// The namespace fields read from the identify-namespace page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NamespaceInfo {
    /// Namespace size in logical blocks.
    pub nsze: u64,
    /// Namespace capacity in logical blocks.
    pub ncap: u64,
    /// Number of LBA formats.
    pub nlbaf: u8,
    /// Format index selected by `FLBAS`.
    pub format_index: u8,
    /// Logical block size in bytes.
    pub block_size: u32,
}

/// Parse the controller identify page.
pub fn parse_identify_controller(bytes: &[u8]) -> Option<ControllerInfo> {
    if bytes.len() < 84 {
        return None;
    }
    Some(ControllerInfo {
        mdts: bytes[77],
        cntlid: u16::from_le_bytes([bytes[78], bytes[79]]),
        version: u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]),
    })
}

/// Parse the namespace identify page.
pub fn parse_identify_namespace(bytes: &[u8]) -> Option<NamespaceInfo> {
    // NSZE, NCAP, NLBAF, FLBAS, and the first LBA format (offset 128).
    if bytes.len() < 132 {
        return None;
    }
    let nsze = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let ncap = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    let nlbaf = bytes[25];
    let flbas = bytes[26];
    let format_index = flbas & 0x0F;
    let format = 128 + usize::from(format_index) * 4;
    if format + 2 >= bytes.len() {
        return None;
    }
    let lbads = bytes[format + 2];
    if lbads > 31 {
        return None;
    }
    Some(NamespaceInfo {
        nsze,
        ncap,
        nlbaf,
        format_index,
        block_size: 1u32 << lbads,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_encode_the_documented_dwords() {
        let identify = Command::identify(7, 1, CNS_NAMESPACE);
        assert_eq!(identify.dwords[0], 0x0007_0006);
        assert_eq!(identify.dwords[1], 1);
        assert_eq!(identify.dwords[10], 0);

        let read = Command::read(5, 1, 0x1_0000_0123, 7);
        assert_eq!(read.dwords[0], 5 << 16 | 0x02);
        assert_eq!(read.dwords[1], 1);
        assert_eq!(read.dwords[10], 0x123);
        assert_eq!(read.dwords[11], 1);
        assert_eq!(read.dwords[12], 7);

        let write = Command::write(1, 1, 0, 0);
        assert_eq!(write.dwords[0], 1 << 16 | NVM_WRITE as u32);

        let flush = Command::flush(2, 1);
        assert_eq!(flush.dwords[0], 2 << 16 | NVM_FLUSH as u32);
        assert_eq!(flush.dwords[1], 1);
    }

    #[test]
    fn queue_creation_encodes_size_minus_one_and_vectors() {
        let cq = Command::create_cq(1, 1, 8, 2);
        assert_eq!(cq.dwords[10], 1 | (7 << 16));
        assert_eq!(cq.dwords[11], 1 | (1 << 1) | (2 << 16));
        let sq = Command::create_sq(2, 1, 8, 1);
        assert_eq!(sq.dwords[10], 1 | (7 << 16));
        assert_eq!(sq.dwords[11], 1 | (1 << 16));
        let delete = Command::delete_queue(3, ADMIN_DELETE_SQ, 1);
        assert_eq!(delete.dwords[10], 1);
    }

    #[test]
    fn prps_use_the_list_only_when_a_buffer_crosses_a_page() {
        let plan = plan_prps(0x1000, 4096, 4096).expect("plan");
        assert!(!plan.needs_list());
        assert_eq!(plan.prp1, 0x1000);

        let plan = plan_prps(0x1F00, 256, 4096).expect("plan");
        assert!(!plan.needs_list());

        let plan = plan_prps(0x1F00, 1024, 4096).expect("crosses");
        assert!(!plan.needs_list());
        assert_eq!(plan.prp2, 0x2000);

        let plan = plan_prps(0x1000, 8192, 4096).expect("two pages");
        assert!(!plan.needs_list());
        assert_eq!(plan.prp2, 0x2000);

        let plan = plan_prps(0x1800, 0x3000, 4096).expect("four pages");
        assert_eq!(plan.list_entries, 3);
        assert_eq!(plan.prp2, 0);

        let plan = plan_prps(0x1000, 16384, 4096).expect("four pages aligned");
        assert_eq!(plan.list_entries, 3);
    }

    #[test]
    fn prp_lists_are_filled_with_following_pages() {
        let mut list = [0u64; 4];
        let count = fill_prp_list(&mut list, 0x1800, 0x3000, 4096).expect("fill");
        assert_eq!(count, 3);
        assert_eq!(list[..3], [0x2000, 0x3000, 0x4000]);
        assert_eq!(fill_prp_list(&mut list[..1], 0x1800, 0x3000, 4096), None);
        assert_eq!(fill_prp_list(&mut list, 0x1000, 16, 4096), Some(0));
        assert_eq!(plan_prps(0x1000, 1, 0), None);
    }

    #[test]
    fn completion_decodes_status_phase_and_identifier() {
        let dword3 = 0x8000_0000 | (1 << 16) | (0x2A << 17) | 7;
        let completion = Completion::from_dwords([0x1234, 0, 0x0002_0001, dword3]);
        assert_eq!(completion.result, 0x1234);
        assert_eq!(completion.sq_head, 1);
        assert_eq!(completion.sq_id, 2);
        assert_eq!(completion.cid, 7);
        assert!(completion.phase);
        assert_eq!(completion.status, 0x2A);
        assert!(completion.do_not_retry);
        assert!(!completion.success());
        assert!(Completion::from_dwords([0, 0, 0, 1 << 16]).success());
    }

    #[test]
    fn completion_parses_little_endian_bytes() {
        let mut bytes = [0u8; 16];
        bytes[0..4].copy_from_slice(&0xABCDu32.to_le_bytes());
        bytes[12..16].copy_from_slice(&(1u32 << 16).to_le_bytes());
        let completion = Completion::parse(&bytes).expect("completion");
        assert_eq!(completion.result, 0xABCD);
        assert!(completion.success());
        assert!(completion.phase);
        assert!(Completion::parse(&bytes[..15]).is_none());
    }

    #[test]
    fn doorbell_stride_follows_the_capability() {
        assert_eq!(doorbell_offset(0, false, 0), Some(0x1000));
        assert_eq!(doorbell_offset(0, true, 0), Some(0x1004));
        assert_eq!(doorbell_offset(1, false, 0), Some(0x1008));
        assert_eq!(doorbell_offset(1, true, 1), Some(0x1018));
        assert_eq!(doorbell_offset(3, false, 2), Some(0x1060));
        assert_eq!(doorbell_offset(0, false, 16), None);
    }

    #[test]
    fn controller_configuration_sets_enable_and_entry_sizes() {
        let cc = controller_configuration(6, 4);
        assert_eq!(cc & CC_ENABLE, CC_ENABLE);
        assert_eq!((cc >> CC_IOSQES_SHIFT) & 0xF, 6);
        assert_eq!((cc >> CC_IOCQES_SHIFT) & 0xF, 4);
        assert_eq!((cc >> CC_CSS_SHIFT) & 0x7, 0);
    }

    #[test]
    fn identify_pages_are_parsed_without_panicking() {
        let mut controller = [0u8; 4096];
        controller[77] = 7;
        controller[78..80].copy_from_slice(&0x1234u16.to_le_bytes());
        controller[80..84].copy_from_slice(&0x0001_0400u32.to_le_bytes());
        let info = parse_identify_controller(&controller).expect("controller");
        assert_eq!(info.mdts, 7);
        assert_eq!(info.cntlid, 0x1234);
        assert_eq!(info.version, 0x0001_0400);
        assert!(parse_identify_controller(&controller[..64]).is_none());

        let mut namespace = [0u8; 4096];
        namespace[0..8].copy_from_slice(&2048u64.to_le_bytes());
        namespace[8..16].copy_from_slice(&2048u64.to_le_bytes());
        namespace[25] = 0;
        namespace[26] = 0;
        namespace[130] = 9; // LBADS: 512-byte blocks
        let info = parse_identify_namespace(&namespace).expect("namespace");
        assert_eq!(info.nsze, 2048);
        assert_eq!(info.ncap, 2048);
        assert_eq!(info.block_size, 512);
        assert!(parse_identify_namespace(&namespace[..64]).is_none());
    }

    #[test]
    fn command_serialisation_is_little_endian_and_fixed_size() {
        let command = Command::read(1, 1, 0x0102_0304_0506_0708, 1);
        let bytes = command.to_bytes();
        assert_eq!(bytes.len(), 64);
        assert_eq!(&bytes[40..44], &0x0506_0708u32.to_le_bytes());
        assert_eq!(&bytes[44..48], &0x0102_0304u32.to_le_bytes());
        assert_eq!(core::mem::size_of::<Command>(), 64);
    }
}
