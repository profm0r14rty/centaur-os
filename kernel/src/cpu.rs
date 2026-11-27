//! Low-level x86-64 helpers used by the early kernel: idle, interrupt
//! control, CPU identification, stack bounds, and the QEMU debug-exit port.
//!
//! Every routine here is a thin wrapper around one or two instructions so
//! callers never have to write inline assembly themselves.

use core::sync::atomic::{AtomicU64, Ordering};

use centaur_cpu::CpuidResult;

/// Stack pointer captured at the kernel entry point.
static STACK_TOP: AtomicU64 = AtomicU64::new(0);

/// Halt the CPU until the next interrupt arrives.
#[inline]
pub fn hlt() {
    // SAFETY: `hlt` only idles the current CPU; it cannot fault and is always
    // safe to execute in ring 0.
    unsafe {
        core::arch::asm!("hlt", options(nomem, nostack, preserves_flags));
    }
}

/// Disable maskable interrupts on the current CPU.
#[inline]
pub fn disable_interrupts() {
    // SAFETY: `cli` is the documented instruction for masking interrupts; it
    // only changes the current CPU's interrupt flag.
    unsafe {
        core::arch::asm!("cli", options(nomem, nostack));
    }
}

/// Enable maskable interrupts on the current CPU.
#[inline]
pub fn enable_interrupts() {
    // SAFETY: the IDT is installed before this is called; `sti` only changes
    // the current CPU's interrupt flag.
    unsafe {
        core::arch::asm!("sti", options(nomem, nostack));
    }
}

/// Execute a breakpoint instruction.
#[inline]
pub fn int3() {
    // SAFETY: `int3` raises vector 3 through the installed IDT. The kernel's
    // #BP handler is designed to return.
    unsafe {
        core::arch::asm!("int3", options(nomem, nostack, preserves_flags));
    }
}

/// Raise vector 0 through the installed IDT.
///
/// A software `int` is used by the trap self-test because it saves the
/// instruction after the `int` rather than re-executing a faulting `div`.
#[inline]
pub fn int0() {
    // SAFETY: `int 0` raises vector 0 through the installed IDT.
    unsafe {
        core::arch::asm!("int 0", options(nomem, nostack, preserves_flags));
    }
}

/// Halt forever with interrupts disabled.
///
/// Used at the end of the panic path and as the final state of `kmain`.
pub fn halt_loop() -> ! {
    disable_interrupts();
    loop {
        hlt();
    }
}

/// Return the current CPU's initial APIC id (from CPUID leaf 1).
pub fn id() -> u32 {
    let ebx: u32;
    // SAFETY: CPUID is available on every x86-64 CPU. Leaf 1 is always
    // supported, and we only read EBX; EAX/ECX/EDX are declared clobbered.
    // LLVM reserves RBX as an internal register, so it cannot be an operand;
    // save and restore it around the instruction instead.
    unsafe {
        core::arch::asm!(
            "push rbx",
            "cpuid",
            "mov {ebx:e}, ebx",
            "pop rbx",
            ebx = out(reg) ebx,
            inout("eax") 1u32 => _,
            out("ecx") _,
            out("edx") _,
            options(nomem),
        );
    }
    (ebx >> 24) & 0xFF
}

/// Read the current stack pointer.
#[inline]
pub fn read_rsp() -> u64 {
    let value: u64;
    // SAFETY: reading RSP has no side effects.
    unsafe {
        core::arch::asm!("mov {}, rsp", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Read the current frame pointer.
#[inline]
pub fn read_rbp() -> u64 {
    let value: u64;
    // SAFETY: reading RBP has no side effects.
    unsafe {
        core::arch::asm!("mov {}, rbp", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Record the stack pointer at entry so the panic tracer can bound its walk.
pub fn init_stack_bounds() {
    STACK_TOP.store(read_rsp(), Ordering::Release);
}

/// Return the stack pointer captured at entry, or `0` before initialisation.
pub fn stack_top() -> u64 {
    STACK_TOP.load(Ordering::Acquire)
}

/// Leave QEMU through the `isa-debug-exit` device.
///
/// QEMU maps the written byte `value` to process exit code `(value << 1) | 1`.
/// When the device is not attached (normal interactive boots) the write is
/// ignored by the platform.
pub fn isa_debug_exit(value: u8) {
    // SAFETY: port 0xf4 belongs to the `isa-debug-exit` device when QEMU is
    // started with it; otherwise the write has no effect.
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") 0xf4u16,
            in("al") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// QEMU exit value used by a passing boot smoke test (exit code 33).
#[cfg(not(any(feature = "qtest-panic", feature = "qtest-double-fault")))]
pub const QTEST_BOOT_OK: u8 = 0x10;
/// QEMU exit value used by a panic in test mode (exit code 35).
pub const QTEST_PANIC: u8 = 0x11;
/// QEMU exit value used after the double-fault self-test (exit code 37).
#[cfg(feature = "qtest-double-fault")]
pub const QTEST_DOUBLE_FAULT: u8 = 0x12;

/// Execute `CPUID` with the supplied leaf and subleaf.
pub fn cpuid(leaf: u32, subleaf: u32) -> CpuidResult {
    let eax: u32;
    let ebx: u32;
    let ecx: u32;
    let edx: u32;
    // SAFETY: CPUID is available on every x86-64 CPU. RBX is saved and
    // restored because LLVM reserves it for its own use and it cannot be an
    // inline-asm output operand.
    unsafe {
        core::arch::asm!(
            "push rbx",
            "cpuid",
            "mov {ebx:e}, ebx",
            "pop rbx",
            ebx = out(reg) ebx,
            inout("eax") leaf => eax,
            inout("ecx") subleaf => ecx,
            out("edx") edx,
            options(nomem),
        );
    }
    CpuidResult::new(eax, ebx, ecx, edx)
}

/// Read a model-specific register.
pub fn rdmsr(msr: u32) -> u64 {
    let low: u32;
    let high: u32;
    // SAFETY: RDMSR is legal in ring 0. The caller is responsible for choosing
    // an MSR that exists on this CPU.
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") msr,
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags),
        );
    }
    (high as u64) << 32 | low as u64
}

/// Write a model-specific register.
pub fn wrmsr(msr: u32, value: u64) {
    let low = value as u32;
    let high = (value >> 32) as u32;
    // SAFETY: WRMSR is legal in ring 0. The caller is responsible for choosing
    // an MSR and value that exist on this CPU.
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") low,
            in("edx") high,
        );
    }
}

/// Read `CR0`.
pub fn read_cr0() -> u64 {
    let value: u64;
    // SAFETY: reading a control register has no side effects in ring 0.
    unsafe {
        core::arch::asm!("mov {}, cr0", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Write `CR0`.
pub fn write_cr0(value: u64) {
    // SAFETY: the caller passes a valid CR0 image. Writing CR0 changes paging
    // and protection semantics, so the compiler must not reorder memory
    // accesses across this instruction (no `nomem`).
    unsafe {
        core::arch::asm!("mov cr0, {}", in(reg) value, options(nostack));
    }
}

/// Read `CR4`.
pub fn read_cr4() -> u64 {
    let value: u64;
    // SAFETY: reading a control register has no side effects in ring 0.
    unsafe {
        core::arch::asm!("mov {}, cr4", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Write `CR4`.
pub fn write_cr4(value: u64) {
    // SAFETY: the caller passes a valid CR4 image; the features it enables are
    // checked against CPUID before use.
    unsafe {
        core::arch::asm!("mov cr4, {}", in(reg) value, options(nostack));
    }
}

/// Read `CR3` (the paging-structure base, including any PCID bits).
pub fn read_cr3() -> u64 {
    let value: u64;
    // SAFETY: reading a control register has no side effects in ring 0.
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Write `CR3`. Writing the current value also flushes non-global TLB entries,
/// which is how [`crate::mmio`] makes a new mapping visible without `INVLPG`.
pub fn write_cr3(value: u64) {
    // SAFETY: the caller passes a valid CR3 image; the write changes the
    // translation regime, so memory accesses must not be reordered across it.
    unsafe {
        core::arch::asm!("mov cr3, {}", in(reg) value, options(nostack));
    }
}

/// Read `CR2`, the page-fault linear address.
pub fn read_cr2() -> u64 {
    let value: u64;
    // SAFETY: reading CR2 has no side effects in ring 0.
    unsafe {
        core::arch::asm!("mov {}, cr2", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Read the time-stamp counter with a leading `LFENCE` for ordering.
pub fn rdtsc() -> u64 {
    let low: u32;
    let high: u32;
    // SAFETY: RDTSC is available on every x86-64 CPU. LFENCE prevents later
    // loads from moving before the read without serialising the whole CPU.
    unsafe {
        core::arch::asm!(
            "lfence",
            "rdtsc",
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags),
        );
    }
    (high as u64) << 32 | low as u64
}

/// Write one byte to an I/O port.
pub fn outb(port: u16, value: u8) {
    // SAFETY: port I/O is a ring-0 operation; the caller owns the device.
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") port,
            in("al") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Read one byte from an I/O port.
pub fn inb(port: u16) -> u8 {
    let value: u8;
    // SAFETY: port I/O is a ring-0 operation; the caller owns the device.
    unsafe {
        core::arch::asm!(
            "in al, dx",
            out("al") value,
            in("dx") port,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

/// Short delay for slow legacy devices (a write to the unused port 0x80).
pub fn io_wait() {
    // SAFETY: port 0x80 is the traditional POST diagnostic port; writing zero
    // has no architectural effect.
    unsafe {
        core::arch::asm!(
            "out 0x80, al",
            in("al") 0u8,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Read a 64-bit random value with `RDRAND`, if the instruction succeeds.
pub fn rdrand64() -> Option<u64> {
    let value: u64;
    let ok: u8;
    // SAFETY: the caller checks CPUID before calling; the instruction is a
    // non-faulting random-number read and reports failure through CF.
    unsafe {
        core::arch::asm!(
            "rdrand {value}",
            "setc {ok}",
            value = out(reg) value,
            ok = out(reg_byte) ok,
            options(nomem, nostack),
        );
    }
    if ok != 0 {
        Some(value)
    } else {
        None
    }
}

/// Read a 64-bit seed with `RDSEED`, if the instruction succeeds.
pub fn rdseed64() -> Option<u64> {
    let value: u64;
    let ok: u8;
    // SAFETY: the caller checks CPUID before calling; the instruction is a
    // non-faulting seed read and reports failure through CF.
    unsafe {
        core::arch::asm!(
            "rdseed {value}",
            "setc {ok}",
            value = out(reg) value,
            ok = out(reg_byte) ok,
            options(nomem, nostack),
        );
    }
    if ok != 0 {
        Some(value)
    } else {
        None
    }
}
