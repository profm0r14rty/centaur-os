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
    // only changes the current CPU's interrupt flag. `nomem` is deliberately
    // omitted so the compiler cannot move shared-memory accesses across the
    // flag change (the wait/queue pattern relies on that ordering).
    unsafe {
        core::arch::asm!("cli", options(nostack));
    }
}

/// Enable maskable interrupts on the current CPU.
#[inline]
pub fn enable_interrupts() {
    // SAFETY: the IDT is installed before this is called; `sti` only changes
    // the current CPU's interrupt flag. As with `cli`, this is a compiler
    // barrier for shared-memory accesses.
    unsafe {
        core::arch::asm!("sti", options(nostack));
    }
}

/// Execute a breakpoint instruction.
#[cfg(feature = "selftest")]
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
#[cfg(feature = "selftest")]
#[inline]
pub fn int0() {
    // SAFETY: `int 0` raises vector 0 through the installed IDT.
    unsafe {
        core::arch::asm!("int 0", options(nomem, nostack, preserves_flags));
    }
}

/// Raise vector 8 through the installed IDT (double-fault gate).
#[cfg(feature = "qtest-double-fault")]
#[inline]
pub fn int8() {
    // SAFETY: `int 8` enters the #DF handler, which is installed and runs on
    // IST1. Used only by the qtest build, which exits from the handler.
    unsafe {
        core::arch::asm!("int 8", options(nomem, nostack));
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
#[cfg(feature = "qtest")]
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
#[cfg(feature = "qtest")]
#[cfg(not(any(feature = "qtest-panic", feature = "qtest-double-fault")))]
pub const QTEST_BOOT_OK: u8 = 0x10;
/// QEMU exit value used by a panic in test mode (exit code 35).
#[cfg(feature = "qtest")]
pub const QTEST_PANIC: u8 = 0x11;
/// QEMU exit value used after the double-fault self-test (exit code 37).
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-double-fault")]
pub const QTEST_DOUBLE_FAULT: u8 = 0x12;
/// QEMU exit value after the read-only page test (exit code 39).
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-ro-page")]
pub const QTEST_RO_PAGE: u8 = 0x13;
/// QEMU exit value after the stack-overflow test (exit code 41).
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-stack-overflow")]
pub const QTEST_STACK_OVERFLOW: u8 = 0x14;
/// QEMU exit value after the lockdep inversion test (exit code 43).
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-lockdep")]
pub const QTEST_LOCKDEP: u8 = 0x15;
/// QEMU exit value after the injected-key test (exit code 45).
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-input")]
pub const QTEST_INPUT: u8 = 0x16;
/// QEMU exit value after the virtio-blk test (exit code 47).
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-virtio-blk")]
pub const QTEST_VIRTIO_BLK: u8 = 0x17;
/// QEMU exit value after the NVMe test (exit code 49).
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-nvme")]
pub const QTEST_NVME: u8 = 0x18;

/// Exit code: the virtio-net/ARP gate passed.
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-net-arp")]
pub const QTEST_NET_ARP: u8 = 0x19;

/// Exit code: the DHCP/ping/DNS gate passed.
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-net-stack")]
pub const QTEST_NET_STACK: u8 = 0x1A;

/// Exit code: the 10 MiB TCP loopback gate passed.
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-net-tcp")]
pub const QTEST_NET_TCP: u8 = 0x1B;

/// Exit code: the KASLR address-report gate passed.
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-kaslr")]
pub const QTEST_KASLR: u8 = 0x1C;
/// The benchmark build completed its privileged measurements.
#[allow(dead_code)] // consumed by the qtest-bench build
pub const QTEST_BENCH: u8 = 0x1E;
/// The boot profiler printed its Hoofprint event counts.
#[allow(dead_code)] // consumed by the qtest-bootprofile build
pub const QTEST_BOOTPROFILE: u8 = 0x1F;

/// Exit code: the kernel-hardening negative gate passed.
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-negative")]
pub const QTEST_NEGATIVE: u8 = 0x1D;

/// Exit code: the PAT programming regression gate passed.
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-pat")]
pub const QTEST_PAT: u8 = 0x20;

/// Exit code after the AHCI/SATA self-test (QEMU exit 67).
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-ahci")]
pub const QTEST_AHCI: u8 = 0x21;

/// Exit code after the xHCI/USB HID input gate (QEMU exit 69).
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-usb-input")]
pub const QTEST_USB_INPUT: u8 = 0x22;

/// Exit code after the USB hub enumeration gate (QEMU exit 71).
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-usb-hub")]
pub const QTEST_USB_HUB: u8 = 0x23;
/// The splash screenshot case drew, held, and handed off (exit 73).
#[cfg(feature = "qtest")]
#[cfg(feature = "qtest-splash")]
pub const QTEST_SPLASH: u8 = 0x24;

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

/// Read the extended control register `XCR0`.
///
/// # Safety
///
/// `XGETBV` is only legal when `CR4.OSXSAVE` is set. The caller must have
/// checked `CPUID.1:ECX[27]` and enabled the bit.
pub unsafe fn xgetbv0() -> u64 {
    let low: u32;
    let high: u32;
    // SAFETY: the caller guarantees OSXSAVE is enabled.
    unsafe {
        core::arch::asm!(
            "xgetbv",
            in("ecx") 0u32,
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags),
        );
    }
    (high as u64) << 32 | low as u64
}

/// Write the extended control register `XCR0`.
///
/// # Safety
///
/// `XSETBV` is only legal when `CR4.OSXSAVE` is set, and `value` may only
/// contain state components the CPU advertises and that the kernel has enabled
/// in its per-thread save area.
pub unsafe fn xsetbv0(value: u64) {
    let low = value as u32;
    let high = (value >> 32) as u32;
    // SAFETY: the caller guarantees OSXSAVE and a supported component mask.
    unsafe {
        core::arch::asm!(
            "xsetbv",
            in("ecx") 0u32,
            in("eax") low,
            in("edx") high,
            options(nostack),
        );
    }
}

/// Set `CR0.TS`, making the next FPU instruction raise `#NM`.
pub fn set_ts() {
    let cr0 = read_cr0();
    write_cr0(cr0 | (1 << 3));
}

/// Clear `CR0.TS`.
pub fn clear_ts() {
    let cr0 = read_cr0();
    write_cr0(cr0 & !(1 << 3));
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

/// Invalidate the TLB entry for one virtual address.
pub fn invlpg(virtual_address: u64) {
    // SAFETY: `invlpg` only discards a cached translation for the current CPU;
    // it cannot fault for a canonical address.
    unsafe {
        core::arch::asm!("invlpg [{}]", in(reg) virtual_address, options(nostack, preserves_flags));
    }
}

/// Flush every non-global TLB entry by reloading `CR3`.
pub fn flush_tlb() {
    write_cr3(read_cr3());
}

/// Read the current `RFLAGS` image.
pub fn read_flags() -> u64 {
    let value: u64;
    // SAFETY: pushing and popping the flags register has no side effects beyond
    // the stack slot the instruction itself uses.
    unsafe {
        core::arch::asm!("pushfq", "pop {}", out(reg) value, options(nomem, preserves_flags));
    }
    value
}

/// Write the `RFLAGS` image. Used to restore the caller's interrupt state.
pub fn write_flags(value: u64) {
    // SAFETY: the caller passes a previously captured flags image; changing IF
    // is the documented purpose. Memory accesses must not be reordered across
    // the restore, so `nomem` is deliberately not used.
    unsafe {
        core::arch::asm!("push {}", "popfq", in(reg) value, options(nostack));
    }
}

/// Read the `IA32_PAT` MSR.
pub fn read_pat() -> u64 {
    rdmsr(0x277)
}

/// Whether `CR4.SMAP` is enabled.
pub fn smap_enabled() -> bool {
    read_cr4() & (1 << 21) != 0
}

/// Clear the alignment-check flag (`AC`), closing a SMAP bypass window.
///
/// The caller must only execute this when [`smap_enabled`] is true; `CLAC`
/// raises `#UD` on CPUs without SMAP.
pub fn clear_ac() {
    // SAFETY: `CLAC` is available whenever CR4.SMAP is set, which the caller
    // checks. It only clears RFLAGS.AC.
    unsafe {
        core::arch::asm!("clac", options(nomem, nostack));
    }
}

/// Write the `IA32_PAT` MSR.
pub fn write_pat(value: u64) {
    wrmsr(0x277, value);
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

/// Arm `monitor` on `address`.
///
/// # Safety
///
/// The caller must have checked `CPUID.1:ECX[3]` and `IA32_MISC_ENABLE[18]`.
/// `address` must be a valid, writable linear address.
pub unsafe fn monitor(address: *const u64) {
    // SAFETY: the caller guarantees the feature is present and the address is
    // mapped; `monitor` only arms the monitor for this CPU.
    unsafe {
        core::arch::asm!(
            "monitor",
            in("rax") address,
            in("ecx") 0u32,
            in("edx") 0u32,
            options(nostack, preserves_flags),
        );
    }
}

/// Enter the `mwait` state.
///
/// # Safety
///
/// The caller must have checked `CPUID.1:ECX[3]` and `IA32_MISC_ENABLE[18]`,
/// and must have armed `monitor` for the wake address.
pub unsafe fn mwait() {
    // SAFETY: the caller guarantees the feature is present; `mwait` wakes on
    // any interrupt or on a store to the monitored address.
    unsafe {
        core::arch::asm!(
            "mwait",
            in("eax") 0u32,
            in("ecx") 0u32,
            options(nostack, preserves_flags),
        );
    }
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

/// Write a 32-bit dword to an I/O port.
pub fn outl(port: u16, value: u32) {
    // SAFETY: port I/O is a ring-0 operation; the caller owns the device.
    unsafe {
        core::arch::asm!(
            "out dx, eax",
            in("dx") port,
            in("eax") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Read a 32-bit dword from an I/O port.
pub fn inl(port: u16) -> u32 {
    let value: u32;
    // SAFETY: port I/O is a ring-0 operation; the caller owns the device.
    unsafe {
        core::arch::asm!(
            "in eax, dx",
            out("eax") value,
            in("dx") port,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

/// Write a 16-bit word to an I/O port.
pub fn outw(port: u16, value: u16) {
    // SAFETY: port I/O is a ring-0 operation; the caller owns the device.
    unsafe {
        core::arch::asm!(
            "out dx, ax",
            in("dx") port,
            in("ax") value,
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
