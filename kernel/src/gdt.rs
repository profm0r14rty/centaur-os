//! Global Descriptor Table, Task State Segment, and exception stacks.
//!
//! Each CPU gets its own GDT and TSS: the TSS carries that CPU's `RSP0` and its
//! four Interrupt Stack Table entries, so the descriptor tables cannot be
//! shared between processors. The GDT layout itself is identical everywhere and
//! is fixed by the `SYSRET` path: user data must precede user code.
//!
//! # Layout
//!
//! `IST1` is used by `#DF`, `IST2` by NMI, `IST3` by `#MC`, and `IST4` by
//! `#PF`. The stacks come from [`crate::mm::stack`], which allocates one guard
//! page and one mapped region per stack. `RSP0` is updated on every context
//! switch by [`set_rsp0`] through the calling CPU's own record.
//!
//! Everything in the per-CPU arrays is written once during that CPU's bring-up,
//! before its interrupts are enabled. The only later writer is `TSS.RSP0`,
//! written by the scheduler on the CPU that owns the TSS.

use core::mem::size_of;

use centaur_cpu::descriptor::{
    kernel_code_descriptor, kernel_data_descriptor, tss_descriptor, user_code_descriptor,
    user_data_descriptor, DescriptorTablePointer, Tss, GDT_ENTRIES, TSS_SELECTOR,
};

use crate::cpu;
use crate::mm::stack;
use crate::percpu::{self, MAX_CPUS};
use crate::sync::SyncUnsafeCell;

/// The GDT slots for every CPU. The TSS descriptor occupies slots 5 and 6.
static GDTS: [SyncUnsafeCell<[u64; GDT_ENTRIES]>; MAX_CPUS] =
    [const { SyncUnsafeCell::new([0; GDT_ENTRIES]) }; MAX_CPUS];

/// One TSS, aligned so the 64-bit fields start at a cache-friendly boundary.
// The field is only ever accessed through its address (the GDT descriptor and
// the raw pointer in `init`), so the compiler cannot see a direct read.
#[allow(dead_code)]
#[repr(align(64))]
struct AlignedTss(Tss);

/// The per-CPU TSS. Each entry is installed at [`TSS_SELECTOR`] in that CPU's
/// GDT.
static TSSES: [SyncUnsafeCell<AlignedTss>; MAX_CPUS] =
    [const { SyncUnsafeCell::new(AlignedTss(Tss::new())) }; MAX_CPUS];

/// Address of `cpu`'s TSS, for the per-CPU record.
pub fn tss_ptr(cpu: u32) -> *mut Tss {
    let index = (cpu as usize).min(MAX_CPUS - 1);
    TSSES[index].get().cast::<Tss>()
}

/// Build and load the GDT/TSS for `cpu`.
///
/// For the bootstrap processor this runs after the page tables switch and
/// before interrupts are enabled. Application processors call it from their
/// bring-up path with interrupts still disabled.
///
/// `kernel_stack` is the initial `TSS.RSP0`. It may be zero for an AP whose
/// idle stack is installed later in the same bring-up sequence; interrupts stay
/// disabled until that pointer is valid.
pub fn init(cpu: u32, kernel_stack: u64) {
    let index = (cpu as usize).min(MAX_CPUS - 1);
    // SAFETY: this is the single writer of `index`'s GDT and TSS. The CPU that
    // owns them runs this with interrupts disabled, and no other CPU touches
    // this slot.
    unsafe {
        let tss = tss_ptr(cpu);
        core::ptr::write(tss, Tss::new());
        (*tss).set_rsp0(kernel_stack);
        (*tss).set_ist(1, stack::ist_top(index, 1));
        (*tss).set_ist(2, stack::ist_top(index, 2));
        (*tss).set_ist(3, stack::ist_top(index, 3));
        (*tss).set_ist(4, stack::ist_top(index, 4));

        let descriptor = tss_descriptor(tss as u64, size_of::<Tss>() as u32 - 1);
        let gdt = GDTS[index].get().cast::<u64>();
        core::ptr::write(gdt.add(0), 0);
        core::ptr::write(gdt.add(1), kernel_code_descriptor());
        core::ptr::write(gdt.add(2), kernel_data_descriptor());
        core::ptr::write(gdt.add(3), user_data_descriptor());
        core::ptr::write(gdt.add(4), user_code_descriptor());
        core::ptr::write(gdt.add(5), descriptor[0]);
        core::ptr::write(gdt.add(6), descriptor[1]);

        let pointer = DescriptorTablePointer::new(gdt as u64, GDT_ENTRIES, 8);
        // Loading a data selector resets the hidden GS base from the GDT
        // descriptor (base zero). Preserve the per-CPU base across the reload;
        // APs install their record before building their GDT.
        let gs_base = cpu::rdmsr(0xC000_0101);
        load_gdt(&pointer);
        cpu::wrmsr(0xC000_0101, gs_base);
        load_tss();
    }
}

/// Update the ring-0 stack pointer used by interrupts taken from ring 3.
///
/// The scheduler calls this on every context switch so `TSS.RSP0` always points
/// at the top of the running thread's kernel stack on this CPU.
pub fn set_rsp0(stack_top: u64) {
    let tss = percpu::tss_ptr();
    if tss.is_null() {
        return;
    }
    // SAFETY: `tss` is this CPU's TSS, installed by `init`, and only the owning
    // CPU writes `RSP0` while running with interrupts disabled or in a region
    // where a ring-3 entry cannot observe the half-written value.
    unsafe {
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
