//! Interrupt Descriptor Table installation.
//!
//! Every CPU loads its own IDT because the gates that select an IST stack must
//! name that CPU's stacks. The table contents are otherwise identical: all 256
//! gates, with the same assembly stubs.
//!
//! Assembly stubs (see `arch/isr_stubs.s`) push a uniform frame and jump to the
//! Rust dispatcher in [`crate::trap`]. Gates for `#PF`, `#DF`, NMI, and `#MC`
//! select the IST stacks installed by [`crate::gdt`]; the breakpoint gate is
//! the only one reachable from ring 3.
//!
//! `#PF` uses IST4 so a kernel stack overflow can still be reported even though
//! the interrupted stack has no mapped page under it.

use core::mem::size_of;

use centaur_cpu::descriptor::{DescriptorTablePointer, IdtEntry, KERNEL_CODE_SELECTOR};

use crate::percpu::MAX_CPUS;
use crate::sync::SyncUnsafeCell;

// The 256 stubs and the `ISR_TABLE` array live in a separate assembly file so
// the repetitive part is mechanically generated instead of hand-written.
core::arch::global_asm!(include_str!("arch/isr_stubs.s"));

/// Number of IDT gates.
const IDT_ENTRIES: usize = 256;

/// One IDT per CPU. Zeroed gates are overwritten during [`init`].
static IDTS: [SyncUnsafeCell<[IdtEntry; IDT_ENTRIES]>; MAX_CPUS] =
    [const { SyncUnsafeCell::new([IdtEntry::absent(); IDT_ENTRIES]) }; MAX_CPUS];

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

/// Build and load `cpu`'s IDT. Called after that CPU's [`crate::gdt::init`],
/// with interrupts disabled.
pub fn init(cpu: u32) {
    let index = (cpu as usize).min(MAX_CPUS - 1);
    // SAFETY: this is the single writer of this CPU's IDT, done before its
    // interrupts are enabled. Each handler address comes from the linker-
    // generated `ISR_TABLE` whose entries are the 256 assembly stubs.
    unsafe {
        let idt = IDTS[index].get().cast::<IdtEntry>();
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
        crate::bootstep!(6, "idt-before");
        load_idt(&pointer);
        crate::bootstep!(7, "idt-after");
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
