//! A minimal IDT installed as the very first Rust instruction.
//!
//! Before the GDT, TSS, IST stacks, and the real dispatcher exist, an exception
//! would otherwise triple-fault with no output. This table routes every vector
//! to a dedicated assembly stub that forwards the vector, error code, RIP, and
//! CR2 to [`crate::bootmark::early_exception`], which prints one line on COM1
//! and halts.
//!
//! The gates use the null IST index and Limine's ring-0 code selector (0x08),
//! which is also the selector the kernel's own GDT uses. They are replaced by
//! [`crate::idt::init`] once the guarded IST stacks are ready.

use core::mem::size_of;

use centaur_cpu::descriptor::{DescriptorTablePointer, IdtEntry};

use crate::sync::SyncUnsafeCell;

// The stubs and the address table are generated mechanically so every vector
// reports its own number.
core::arch::global_asm!(include_str!("arch/early_isr_stubs.s"));

/// Number of IDT gates.
const IDT_ENTRIES: usize = 256;

/// The early table, overwritten in place by [`init`].
static EARLY_IDT: SyncUnsafeCell<[IdtEntry; IDT_ENTRIES]> =
    SyncUnsafeCell::new([IdtEntry::absent(); IDT_ENTRIES]);

extern "C" {
    /// Stub address for every vector, emitted by `early_isr_stubs.s`.
    static EARLY_ISR_TABLE: [u64; IDT_ENTRIES];
}

/// Build and load the early IDT. Safe to call once, before interrupts exist.
pub fn init() {
    // Use the code selector Limine actually left loaded. Limine's GDT does not
    // use the kernel's fixed 0x08 layout, so hard-coding it would make the
    // first exception delivery fault again and end in a triple fault.
    let code_selector: u16;
    // SAFETY: reading CS has no side effects and cannot fault.
    unsafe {
        core::arch::asm!(
            "mov {selector:x}, cs",
            selector = out(reg) code_selector,
            options(nomem, nostack, preserves_flags),
        );
    }
    // SAFETY: this is the single writer of the early table, called once from
    // `_start` before any interrupt can be delivered or any other CPU runs.
    // Every handler address comes from the linker-generated table.
    unsafe {
        let idt = EARLY_IDT.get().cast::<IdtEntry>();
        let table = &EARLY_ISR_TABLE;
        for (vector, &handler) in table.iter().enumerate() {
            let entry = IdtEntry::interrupt_gate(handler, code_selector, 0, 0);
            core::ptr::write(idt.add(vector), entry);
        }
        let pointer = DescriptorTablePointer::new(idt as u64, IDT_ENTRIES, size_of::<IdtEntry>());
        // SAFETY: `pointer` describes the 256-entry table just built; LIDT does
        // not change flags, and the operand is read from the stack.
        core::arch::asm!(
            "lidt [{pointer}]",
            pointer = in(reg) &pointer,
            options(nostack, preserves_flags),
        );
    }
}
