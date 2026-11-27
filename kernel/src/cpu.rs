//! Low-level x86-64 helpers used by the early kernel: idle, interrupt
//! control, CPU identification, stack bounds, and the QEMU debug-exit port.
//!
//! Every routine here is a thin wrapper around one or two instructions so
//! callers never have to write inline assembly themselves.

use core::sync::atomic::{AtomicU64, Ordering};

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
#[cfg(not(feature = "qtest-panic"))]
pub const QTEST_BOOT_OK: u8 = 0x10;
/// QEMU exit value used by a panic in test mode (exit code 35).
pub const QTEST_PANIC: u8 = 0x11;
