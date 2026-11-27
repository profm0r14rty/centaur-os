//! Global Descriptor Table, Task State Segment, and exception stacks.
//!
//! The GDT layout is fixed by the future `SYSRET` path: user data must precede
//! user code. The TSS supplies `RSP0` for ring-3 interrupts and three Interrupt
//! Stack Table entries: `IST1` for `#DF`, `IST2` for `NMI`, and `IST3` for
//! `#MC`. Each IST has a private static stack; Phase 3 adds guard pages around
//! these stacks when the kernel owns the page tables.
//!
//! Everything here runs once during early boot with interrupts disabled.

use core::mem::size_of;

use centaur_cpu::descriptor::{
    kernel_code_descriptor, kernel_data_descriptor, tss_descriptor, user_code_descriptor,
    user_data_descriptor, DescriptorTablePointer, Tss, GDT_ENTRIES, TSS_SELECTOR,
};

use crate::sync::SyncUnsafeCell;

/// Size of each Interrupt Stack Table stack. The double-fault handler gets a
/// full 16 KiB; the diagnostics it prints are short.
const IST_STACK_SIZE: usize = 16 * 1024;
/// Size of the ring-0 stack used when an interrupt arrives from ring 3.
const RSP0_STACK_SIZE: usize = 32 * 1024;

/// A statically allocated, 16-byte-aligned stack.
#[repr(align(16))]
struct Stack<const N: usize>([u8; N]);

/// Stack for `#DF` (IST1).
static DF_STACK: SyncUnsafeCell<Stack<IST_STACK_SIZE>> =
    SyncUnsafeCell::new(Stack([0; IST_STACK_SIZE]));
/// Stack for `NMI` (IST2).
static NMI_STACK: SyncUnsafeCell<Stack<IST_STACK_SIZE>> =
    SyncUnsafeCell::new(Stack([0; IST_STACK_SIZE]));
/// Stack for `#MC` (IST3).
static MC_STACK: SyncUnsafeCell<Stack<IST_STACK_SIZE>> =
    SyncUnsafeCell::new(Stack([0; IST_STACK_SIZE]));
/// Ring-0 stack pointed to by `TSS.RSP0`.
static RSP0_STACK: SyncUnsafeCell<Stack<RSP0_STACK_SIZE>> =
    SyncUnsafeCell::new(Stack([0; RSP0_STACK_SIZE]));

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

/// Return the top (highest address) of a static stack.
fn stack_top<const N: usize>(stack: &'static SyncUnsafeCell<Stack<N>>) -> u64 {
    stack.get() as u64 + N as u64
}

/// Build and load the GDT/TSS. Called once, before interrupts are enabled.
pub fn init() {
    // SAFETY: this is the single boot-time writer of the GDT and TSS. No other
    // CPU is started, interrupts are disabled, and the structures are only
    // observed by hardware after `lgdt`/`ltr`.
    unsafe {
        let tss = TSS.get().cast::<Tss>();
        core::ptr::write(tss, Tss::new());
        (*tss).set_rsp0(stack_top(&RSP0_STACK));
        (*tss).set_ist(1, stack_top(&DF_STACK));
        (*tss).set_ist(2, stack_top(&NMI_STACK));
        (*tss).set_ist(3, stack_top(&MC_STACK));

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
