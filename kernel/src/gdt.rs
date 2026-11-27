//! Global Descriptor Table, Task State Segment, and exception stacks.
//!
//! The GDT layout is fixed by the future `SYSRET` path: user data must precede
//! user code. The TSS supplies `RSP0` for ring-3 interrupts and four Interrupt
//! Stack Table entries: `IST1` for `#DF`, `IST2` for `NMI`, `IST3` for `#MC`,
//! and `IST4` for `#PF`. The stacks themselves come from
//! [`crate::mm::stack`], which allocates them in a dedicated virtual region with
//! an unmapped guard page below each one.
//!
//! Everything here runs once during early boot with interrupts disabled, after
//! the kernel's own page tables are active.

use core::mem::size_of;

use centaur_cpu::descriptor::{
    kernel_code_descriptor, kernel_data_descriptor, tss_descriptor, user_code_descriptor,
    user_data_descriptor, DescriptorTablePointer, Tss, GDT_ENTRIES, TSS_SELECTOR,
};

use crate::mm::stack;
use crate::sync::SyncUnsafeCell;

/// The GDT slots. The TSS descriptor occupies slots 5 and 6.
static GDT: SyncUnsafeCell<[u64; GDT_ENTRIES]> = SyncUnsafeCell::new([0; GDT_ENTRIES]);

/// The TSS, aligned so the 64-bit fields start at a cache-friendly boundary.
// The field is only ever accessed through its address (the GDT descriptor and
// the raw pointer in `init`), so the compiler cannot see a direct read.
#[allow(dead_code)]
#[repr(align(64))]
struct AlignedTss(Tss);

/// The single TSS installed at [`TSS_SELECTOR`].
static TSS: SyncUnsafeCell<AlignedTss> = SyncUnsafeCell::new(AlignedTss(Tss::new()));

/// Build and load the GDT/TSS. Called once, before interrupts are enabled.
pub fn init() {
    // SAFETY: this is the single boot-time writer of the GDT and TSS. No other
    // CPU is started, interrupts are disabled, and the structures are only
    // observed by hardware after `lgdt`/`ltr`.
    unsafe {
        let tss = TSS.get().cast::<Tss>();
        core::ptr::write(tss, Tss::new());
        (*tss).set_rsp0(stack::boot_top());
        (*tss).set_ist(1, stack::ist_top(1));
        (*tss).set_ist(2, stack::ist_top(2));
        (*tss).set_ist(3, stack::ist_top(3));
        (*tss).set_ist(4, stack::ist_top(4));

        let descriptor = tss_descriptor(tss as u64, size_of::<Tss>() as u32 - 1);
        let gdt = GDT.get().cast::<u64>();
        core::ptr::write(gdt.add(0), 0);
        core::ptr::write(gdt.add(1), kernel_code_descriptor());
        core::ptr::write(gdt.add(2), kernel_data_descriptor());
        core::ptr::write(gdt.add(3), user_data_descriptor());
        core::ptr::write(gdt.add(4), user_code_descriptor());
        core::ptr::write(gdt.add(5), descriptor[0]);
        core::ptr::write(gdt.add(6), descriptor[1]);

        let pointer = DescriptorTablePointer::new(GDT.get() as u64, GDT_ENTRIES, 8);
        load_gdt(&pointer);
        load_tss();
    }
}

/// Update the ring-0 stack pointer used by interrupts taken from ring 3.
///
/// The scheduler calls this on every context switch so `TSS.RSP0` always points
/// at the top of the running thread's kernel stack.
pub fn set_rsp0(stack_top: u64) {
    // SAFETY: the TSS was installed by `init` and is only written from the
    // scheduler with interrupts disabled. `set_rsp0` performs an unaligned
    // write because the TSS is packed.
    unsafe {
        let tss = TSS.get().cast::<Tss>();
        (*tss).set_rsp0(stack_top);
    }
}

/// Load the GDT and reload every segment register.
///
/// CS cannot be written directly, so the routine pushes the new selector and
/// the address of a nearby label and executes a far return. The register/stack
/// contract is: `RDI` holds the [`DescriptorTablePointer`]; `RAX` and the stack
/// are clobbered; all other registers are preserved.
fn load_gdt(pointer: &DescriptorTablePointer) {
    // SAFETY: the pointer refers to the GDT built above. The far return pops
    // the two values pushed here, so the stack is balanced when the asm block
    // ends. Interrupts are disabled, so no interrupt can observe the
    // half-updated segment state.
    unsafe {
        core::arch::asm!(
            "lgdt [rdi]",
            "mov ax, 0x10",
            "mov ds, ax",
            "mov es, ax",
            "mov fs, ax",
            "mov gs, ax",
            "mov ss, ax",
            "push 0x08",
            "lea rax, [rip + 2f]",
            "push rax",
            "retfq",
            "2:",
            in("rdi") pointer,
            out("rax") _,
        );
    }
}

/// Load the task register with the TSS selector.
fn load_tss() {
    // SAFETY: the GDT contains a valid available 64-bit TSS descriptor at
    // `TSS_SELECTOR`; `ltr` only marks it busy.
    unsafe {
        core::arch::asm!(
            "ltr ax",
            in("ax") TSS_SELECTOR,
            options(nomem, nostack, preserves_flags),
        );
    }
}
