//! Interrupt Descriptor Table installation.
//!
//! The table has all 256 gates. Assembly stubs (see `arch/isr_stubs.s`) push a
//! uniform frame and jump to the Rust dispatcher in [`crate::trap`]. Gates for
//! `#PF`, `#DF`, `NMI`, and `#MC` select the TSS IST stacks installed by
//! [`crate::gdt`]; the breakpoint gate is the only one reachable from ring 3 in
//! Phase 2.
//!
//! `#PF` uses IST4 so a kernel stack overflow can still be reported even though
//! the interrupted stack has no mapped page under it.

use core::mem::size_of;

use centaur_cpu::descriptor::{DescriptorTablePointer, IdtEntry, KERNEL_CODE_SELECTOR};

use crate::sync::SyncUnsafeCell;

// The 256 stubs and the `ISR_TABLE` array live in a separate assembly file so
// the repetitive part is mechanically generated instead of hand-written.
core::arch::global_asm!(include_str!("arch/isr_stubs.s"));

/// Number of IDT gates.
const IDT_ENTRIES: usize = 256;

/// The IDT itself. Zeroed gates are overwritten during [`init`].
static IDT: SyncUnsafeCell<[IdtEntry; IDT_ENTRIES]> =
    SyncUnsafeCell::new([IdtEntry::absent(); IDT_ENTRIES]);

// The address table emitted by the assembly stubs.
extern "C" {
    static ISR_TABLE: [u64; IDT_ENTRIES];
}

/// Select the IST index for a vector, or zero when the current stack is used.
const fn ist_for(vector: u8) -> u8 {
    match vector {
        2 => 2,  // NMI -> IST2
        8 => 1,  // #DF -> IST1
        14 => 4, // #PF -> IST4 (survives a kernel stack overflow)
        18 => 3, // #MC -> IST3
        _ => 0,
    }
}

/// Select the gate DPL. Only the breakpoint (and the two legacy software
/// interrupt vectors) may be invoked from ring 3.
const fn dpl_for(vector: u8) -> u8 {
    match vector {
        3..=5 => 3,
        _ => 0,
    }
}

/// Build and load the IDT. Called once after [`crate::gdt::init`].
pub fn init() {
    // SAFETY: this is the single boot-time writer of the IDT, done before
    // interrupts are enabled. Each handler address comes from the linker-
    // generated `ISR_TABLE` whose entries are the 256 assembly stubs.
    unsafe {
        let idt = IDT.get().cast::<IdtEntry>();
        let table = &ISR_TABLE;
        for (vector, &handler) in table.iter().enumerate() {
            let entry = IdtEntry::interrupt_gate(
                handler,
                KERNEL_CODE_SELECTOR,
                ist_for(vector as u8),
                dpl_for(vector as u8),
            );
            core::ptr::write(idt.add(vector), entry);
        }
        let pointer = DescriptorTablePointer::new(idt as u64, IDT_ENTRIES, size_of::<IdtEntry>());
        load_idt(&pointer);
    }
}

/// Load the IDT register.
fn load_idt(pointer: &DescriptorTablePointer) {
    // SAFETY: the pointer refers to the 256-entry table built above. LIDT does
    // not change flags and the operand is read directly from the stack.
    unsafe {
        core::arch::asm!(
            "lidt [{pointer}]",
            pointer = in(reg) pointer,
            options(nostack, preserves_flags),
        );
    }
}
