//! Global Descriptor Table, Task State Segment, and Interrupt Descriptor Table
//! encodings.
//!
//! The GDT layout is fixed because `SYSRET` requires user data to precede user
//! code in exactly this order:
//!
//! ```text
//! 0x00 null
//! 0x08 kernel code
//! 0x10 kernel data
//! 0x18 user data
//! 0x20 user code
//! 0x28 TSS (two 8-byte slots)
//! ```

/// Selector for the null descriptor.
pub const NULL_SELECTOR: u16 = 0x00;
/// Selector for the 64-bit kernel code segment.
pub const KERNEL_CODE_SELECTOR: u16 = 0x08;
/// Selector for the kernel data segment.
pub const KERNEL_DATA_SELECTOR: u16 = 0x10;
/// Selector for the 64-bit user data segment.
pub const USER_DATA_SELECTOR: u16 = 0x18;
/// Selector for the 64-bit user code segment.
pub const USER_CODE_SELECTOR: u16 = 0x20;
/// Selector for the 64-bit Task State Segment.
pub const TSS_SELECTOR: u16 = 0x28;

// SYSRET's fixed layout requirement: user data must precede user code.
const _: () = assert!(USER_DATA_SELECTOR < USER_CODE_SELECTOR);

/// Number of 8-byte slots in the GDT: four standard segments, one null, and a
/// two-slot TSS descriptor.
pub const GDT_ENTRIES: usize = 7;

/// Offset in the Interrupt Descriptor Table where the CPU exception vectors
/// end and platform interrupt vectors begin.
pub const FIRST_EXTERNAL_VECTOR: u8 = 32;

/// Encode a 64-bit code segment descriptor with the supplied privilege level.
///
/// The descriptor is a flat, present, long-mode code segment (`L=1`) with both
/// read and execute allowed. `DPL` selects ring 0 or ring 3.
pub const fn code_descriptor(dpl: u8) -> u64 {
    // DPL lives in bits 13..14 of the access byte, which is byte 5 of the
    // 8-byte descriptor (bits 45..46).
    let dpl = (dpl as u64 & 0x3) << 45;
    // Present | S=1 | type=0xA (execute/read) | DPL | L=1 | G=1, limit=0xFFFFF.
    0x00AF_9A00_0000_FFFF | dpl
}

/// Encode a flat 64-bit data segment descriptor with the supplied privilege
/// level (`S=1`, type `0x2` read/write).
pub const fn data_descriptor(dpl: u8) -> u64 {
    // DPL lives in bits 45..46 of the 64-bit descriptor.
    let dpl = (dpl as u64 & 0x3) << 45;
    // Present | S=1 | type=0x2 (read/write) | DPL | DB=1 | G=1.
    0x00CF_9200_0000_FFFF | dpl
}

/// The ring-0 code descriptor placed at [`KERNEL_CODE_SELECTOR`].
pub const fn kernel_code_descriptor() -> u64 {
    code_descriptor(0)
}

/// The ring-0 data descriptor placed at [`KERNEL_DATA_SELECTOR`].
pub const fn kernel_data_descriptor() -> u64 {
    data_descriptor(0)
}

/// The ring-3 data descriptor placed at [`USER_DATA_SELECTOR`].
pub const fn user_data_descriptor() -> u64 {
    data_descriptor(3)
}

/// The ring-3 code descriptor placed at [`USER_CODE_SELECTOR`].
pub const fn user_code_descriptor() -> u64 {
    code_descriptor(3)
}

/// Encode a 64-bit available TSS descriptor as two GDT slots.
///
/// `base` is the linear address of the [`Tss`] and
/// `limit` is its size minus one. The returned pair is stored little-endian in
/// the two slots starting at [`TSS_SELECTOR`].
pub const fn tss_descriptor(base: u64, limit: u32) -> [u64; 2] {
    let limit = (limit as u64) & 0xF_FFFF;
    let low = (limit & 0xFFFF)
        | ((base & 0xFFFF) << 16)
        | (((base >> 16) & 0xFF) << 32)
        // Present | DPL=0 | S=0 | type=0x9 (available 64-bit TSS).
        | (0x89u64 << 40)
        | (((limit >> 16) & 0xF) << 48)
        | (((base >> 24) & 0xFF) << 56);
    let high = (base >> 32) & 0xFFFF_FFFF;
    [low, high]
}

/// The x86-64 Task State Segment, exactly 104 bytes on the wire.
///
/// The structure is packed because the architecture fixes the field offsets;
/// C alignment would insert padding before the 64-bit fields. A 64-bit TSS has
/// no hardware task switching; it supplies the ring-0 stack pointer (`RSP0`)
/// and the Interrupt Stack Table entries.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct Tss {
    /// Reserved by the architecture; must be zero.
    pub reserved0: u32,
    /// Stack pointer loaded when an interrupt arrives from ring 3 (`RSP0`).
    pub rsp: [u64; 3],
    /// Reserved by the architecture; must be zero.
    pub reserved1: u64,
    /// Interrupt Stack Table entries 1 through 7.
    pub ist: [u64; 7],
    /// Reserved by the architecture; must be zero.
    pub reserved2: u64,
    /// Reserved by the architecture; must be zero.
    pub reserved3: u16,
    /// Offset of the I/O permission bitmap; set to the TSS limit when absent.
    pub iomap_base: u16,
}

impl Tss {
    /// An all-zero TSS with the I/O bitmap disabled.
    ///
    /// Callers fill `rsp[0]` and `ist` before installing the descriptor.
    pub const fn new() -> Self {
        Self {
            reserved0: 0,
            rsp: [0; 3],
            reserved1: 0,
            ist: [0; 7],
            reserved2: 0,
            reserved3: 0,
            iomap_base: core::mem::size_of::<Self>() as u16,
        }
    }

    /// Set the ring-0 stack pointer (`RSP0`).
    pub fn set_rsp0(&mut self, stack_top: u64) {
        // SAFETY: the TSS is packed, so its 64-bit fields may be unaligned.
        // Raw unaligned writes avoid forming a misaligned reference.
        unsafe {
            core::ptr::write_unaligned(core::ptr::addr_of_mut!(self.rsp).cast::<u64>(), stack_top);
        }
    }

    /// Return the ring-0 stack pointer (`RSP0`).
    pub fn rsp0(&self) -> u64 {
        // SAFETY: the TSS is packed; a raw unaligned read is the only legal
        // way to observe a 64-bit field at this offset.
        unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.rsp).cast::<u64>()) }
    }

    /// Set an Interrupt Stack Table entry. `index` is 1-based like the
    /// architecture's IST field.
    pub fn set_ist(&mut self, index: usize, stack_top: u64) {
        if !(1..=7).contains(&index) {
            return;
        }
        // SAFETY: the TSS is packed; `addr_of_mut!` avoids a reference and
        // `write_unaligned` handles a base that is not 8-byte aligned.
        unsafe {
            let slot = core::ptr::addr_of_mut!(self.ist)
                .cast::<u64>()
                .add(index - 1);
            core::ptr::write_unaligned(slot, stack_top);
        }
    }

    /// Return the encoded I/O bitmap base offset.
    pub fn iomap_base(&self) -> u16 {
        // SAFETY: the TSS is packed; an unaligned raw read is required.
        unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.iomap_base)) }
    }

    /// Return an Interrupt Stack Table entry, or zero when `index` is outside
    /// `1..=7`.
    pub fn ist_entry(&self, index: usize) -> u64 {
        if !(1..=7).contains(&index) {
            return 0;
        }
        // SAFETY: the TSS is packed; an unaligned raw read is required.
        unsafe {
            let slot = core::ptr::addr_of!(self.ist).cast::<u64>().add(index - 1);
            core::ptr::read_unaligned(slot)
        }
    }
}

impl Default for Tss {
    fn default() -> Self {
        Self::new()
    }
}

/// The 10-byte operand consumed by `LGDT` and `LIDT`.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DescriptorTablePointer {
    /// Table size in bytes minus one.
    pub limit: u16,
    /// Linear address of the table.
    pub base: u64,
}

impl DescriptorTablePointer {
    /// Build a table pointer for `entries` items of `entry_size` bytes.
    pub const fn new(base: u64, entries: usize, entry_size: usize) -> Self {
        Self {
            limit: (entries * entry_size - 1) as u16,
            base,
        }
    }

    /// Return the table limit.
    pub fn limit(&self) -> u16 {
        // SAFETY: the structure is packed to match the `LGDT`/`LIDT` operand;
        // raw unaligned reads avoid forming a misaligned reference.
        unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.limit)) }
    }

    /// Return the table base address.
    pub fn base(&self) -> u64 {
        // SAFETY: the structure is packed to match the `LGDT`/`LIDT` operand.
        unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(self.base)) }
    }
}

/// One 16-byte x86-64 interrupt gate.
///
/// The fields are stored exactly as the CPU reads them. Use
/// [`IdtEntry::interrupt_gate`] rather than writing fields by hand.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdtEntry {
    offset_low: u16,
    selector: u16,
    /// Bits 0..2 select an IST index (1-based); 0 means the current stack.
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

impl IdtEntry {
    /// An absent gate: all zeroes.
    pub const fn absent() -> Self {
        Self {
            offset_low: 0,
            selector: 0,
            ist: 0,
            type_attr: 0,
            offset_mid: 0,
            offset_high: 0,
            reserved: 0,
        }
    }

    /// Build a present 64-bit interrupt gate.
    ///
    /// `dpl` is 0 for kernel-only vectors and 3 for vectors user code may
    /// invoke through `int`. `ist` is 0 for the current stack or 1..=7 for an
    /// Interrupt Stack Table entry. Interrupt gates clear `IF` on entry, which
    /// keeps handlers from being re-entered by maskable interrupts.
    pub const fn interrupt_gate(handler: u64, selector: u16, ist: u8, dpl: u8) -> Self {
        let type_attr = 0x8E | ((dpl & 0x3) << 5);
        Self {
            offset_low: handler as u16,
            selector,
            ist: ist & 0x7,
            type_attr,
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            reserved: 0,
        }
    }

    /// Return `true` when the present bit is set.
    pub const fn is_present(&self) -> bool {
        self.type_attr & 0x80 != 0
    }

    /// Return the IST index encoded in the gate.
    pub const fn ist(&self) -> u8 {
        self.ist & 0x7
    }

    /// Return the descriptor privilege level encoded in the gate.
    pub const fn dpl(&self) -> u8 {
        (self.type_attr >> 5) & 0x3
    }

    /// Return the handler address encoded in the gate.
    pub const fn handler(&self) -> u64 {
        self.offset_low as u64
            | ((self.offset_mid as u64) << 16)
            | ((self.offset_high as u64) << 32)
    }

    /// Return the code selector encoded in the gate.
    pub const fn selector(&self) -> u16 {
        self.selector
    }
}

/// The byte offset of the saved `CS` field inside
/// [`TrapFrame`](crate::trap::TrapFrame), as consumed by
/// the assembly entry stub to decide whether `swapgs` is required.
pub const TRAP_FRAME_CS_OFFSET: usize = 144;

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    #[test]
    fn descriptor_selectors_match_the_fixed_layout() {
        assert_eq!(
            [
                NULL_SELECTOR,
                KERNEL_CODE_SELECTOR,
                KERNEL_DATA_SELECTOR,
                USER_DATA_SELECTOR,
                USER_CODE_SELECTOR,
                TSS_SELECTOR,
            ],
            [0x00, 0x08, 0x10, 0x18, 0x20, 0x28]
        );
    }

    #[test]
    fn segment_descriptors_encode_present_flat_segments() {
        let kernel_code = kernel_code_descriptor();
        assert_eq!(kernel_code & 0xFFFF, 0xFFFF);
        assert_eq!((kernel_code >> 40) & 0xFF, 0x9A); // P=1, S=1, type=A
        assert_eq!((kernel_code >> 53) & 1, 1); // long mode
        assert_eq!((kernel_code >> 45) & 3, 0); // DPL 0

        let user_code = user_code_descriptor();
        assert_eq!((user_code >> 40) & 0xFF, 0xFA); // P=1, S=1, type=A, DPL=3
        assert_eq!((user_code >> 45) & 3, 3);

        let user_data = user_data_descriptor();
        assert_eq!((user_data >> 40) & 0xFF, 0xF2); // P=1, S=1, type=2, DPL=3
        assert_eq!((user_data >> 45) & 3, 3);
    }

    #[test]
    fn tss_descriptor_round_trips_base_and_limit() {
        let base = 0xFFFF_8000_1234_5678;
        let limit = 103u32;
        let [low, high] = tss_descriptor(base, limit);
        let decoded_limit = (low & 0xFFFF) | (((low >> 48) & 0xF) << 16);
        let decoded_base = ((low >> 16) & 0xFFFF)
            | (((low >> 32) & 0xFF) << 16)
            | (((low >> 56) & 0xFF) << 24)
            | (high << 32);
        assert_eq!(decoded_limit, limit as u64);
        assert_eq!(decoded_base, base);
        assert_eq!((low >> 40) & 0xFF, 0x89); // P=1, S=0, type=9
    }

    #[test]
    fn tss_layout_matches_the_architecture() {
        assert_eq!(size_of::<Tss>(), 104);
        assert_eq!(offset_of!(Tss, rsp), 4);
        assert_eq!(offset_of!(Tss, ist), 36);
        assert_eq!(offset_of!(Tss, iomap_base), 102);
        let mut tss = Tss::new();
        tss.set_rsp0(0x1111);
        tss.set_ist(1, 0x2222);
        tss.set_ist(7, 0x3333);
        assert_eq!(tss.rsp0(), 0x1111);
        assert_eq!(tss.ist_entry(1), 0x2222);
        assert_eq!(tss.ist_entry(7), 0x3333);
        assert_eq!(tss.ist_entry(8), 0);
        assert_eq!(tss.iomap_base(), 104);
    }

    #[test]
    fn descriptor_table_pointer_has_the_lidt_layout() {
        assert_eq!(size_of::<DescriptorTablePointer>(), 10);
        let pointer = DescriptorTablePointer::new(0xDEAD_BEEF, 256, 16);
        assert_eq!(pointer.limit(), 4095);
        assert_eq!(pointer.base(), 0xDEAD_BEEF);
    }

    #[test]
    fn idt_gate_round_trips_handler_selector_and_flags() {
        let gate = IdtEntry::interrupt_gate(0xFFFF_8000_1234_5678, KERNEL_CODE_SELECTOR, 2, 3);
        assert_eq!(size_of::<IdtEntry>(), 16);
        assert!(gate.is_present());
        assert_eq!(gate.handler(), 0xFFFF_8000_1234_5678);
        assert_eq!(gate.selector(), KERNEL_CODE_SELECTOR);
        assert_eq!(gate.ist(), 2);
        assert_eq!(gate.dpl(), 3);
        assert_eq!(gate.type_attr, 0xEE); // P=1, DPL=3, type=0xE
    }

    #[test]
    fn absent_gate_is_not_present() {
        let gate = IdtEntry::absent();
        assert!(!gate.is_present());
        assert_eq!(gate.handler(), 0);
    }

    #[test]
    fn trap_frame_cs_offset_matches_the_structure() {
        assert_eq!(offset_of!(crate::trap::TrapFrame, cs), TRAP_FRAME_CS_OFFSET);
    }
}
