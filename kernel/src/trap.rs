//! Common interrupt dispatcher.
//!
//! The assembly stubs in `arch/isr_stubs.s` present every vector through the
//! same [`TrapFrame`](centaur_cpu::TrapFrame). This module classifies the
//! vector, handles the two recoverable test cases (breakpoint and the
//! deliberately triggered divide error), services the timer and APIC vectors,
//! and prints a full register dump before panicking on a fatal exception.
//!
//! `#DF` runs on IST1 with its own stack. It prints its diagnostic there and,
//! in the `qtest-double-fault` build, exits QEMU with a dedicated status so the
//! gate can prove the path was reached.

use core::fmt;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_cpu::{page_fault_description, vector_name, TrapFrame};

use crate::{apic, console, cpu, serial, timer};

/// Set while the self-test deliberately raises vector 0.
static EXPECT_DIVIDE_ERROR: AtomicBool = AtomicBool::new(false);
/// Number of divide errors caught by the self-test hook.
static DIVIDE_ERRORS: AtomicU64 = AtomicU64::new(0);
/// Number of breakpoints caught by the self-test hook.
static BREAKPOINTS: AtomicU64 = AtomicU64::new(0);

/// Run the trap self-tests: `int3` must return normally, and a deliberate
/// divide error must be caught by the test hook.
///
/// Returns `true` when both counters advanced as expected.
pub fn self_test() -> bool {
    let breakpoints = BREAKPOINTS.load(Ordering::Acquire);
    cpu::int3();
    let breakpoint_ok = BREAKPOINTS.load(Ordering::Acquire) == breakpoints + 1;
    if breakpoint_ok {
        crate::kprintln!("QTEST: int3 ok");
    }

    let divide_errors = DIVIDE_ERRORS.load(Ordering::Acquire);
    EXPECT_DIVIDE_ERROR.store(true, Ordering::Release);
    cpu::int0();
    let divide_ok = DIVIDE_ERRORS.load(Ordering::Acquire) == divide_errors + 1
        && !EXPECT_DIVIDE_ERROR.load(Ordering::Acquire);
    if divide_ok {
        crate::kprintln!("QTEST: divide-error caught");
    }
    breakpoint_ok && divide_ok
}

/// The Rust side of the common assembly entry.
#[no_mangle]
pub extern "C" fn trap_dispatch(frame: &mut TrapFrame) {
    let vector = frame.vector as u8;
    match vector {
        0 => {
            if EXPECT_DIVIDE_ERROR.swap(false, Ordering::AcqRel) {
                DIVIDE_ERRORS.fetch_add(1, Ordering::Release);
                crate::kprintln!("trap: deliberate #DE caught by the test hook");
            } else {
                fatal(frame, "divide error");
            }
        }
        3 => {
            BREAKPOINTS.fetch_add(1, Ordering::Release);
        }
        2 => fatal(frame, "NMI"),
        8 => double_fault(frame),
        14 => page_fault(frame),
        18 => machine_check(frame),
        // Timer and APIC vectors are configured by `apic`/`timer`.
        0x40 => {
            timer::on_tick();
            apic::eoi();
        }
        0xFE => {
            apic::handle_error();
        }
        0xFF => {
            // A spurious APIC interrupt requires no EOI.
        }
        // Remaining CPU exceptions and any unexpected external vector are
        // fatal. Phase 2 has no user-mode or device handler that may recover.
        _ => fatal(frame, vector_name(vector)),
    }
}

/// Print the full frame, then panic with `reason`.
fn fatal(frame: &TrapFrame, reason: &'static str) -> ! {
    emit(format_args!("\x1b[41;97m *** TRAP: {reason} *** \x1b[0m\n"));
    dump(frame);
    panic!("unhandled trap: {reason}");
}

/// Report a `#PF` with `CR2`, the decoded error code, and the saved `RIP`.
fn page_fault(frame: &TrapFrame) -> ! {
    let cr2 = cpu::read_cr2();
    emit(format_args!("\x1b[41;97m *** PAGE FAULT *** \x1b[0m\n"));
    emit(format_args!("  cr2={cr2:#018x}\n"));
    emit(format_args!(
        "  {}\n",
        page_fault_description(frame.error, cr2)
    ));
    emit(format_args!("  rip={:#018x}\n", frame.rip));
    dump(frame);
    panic!("page fault at {cr2:#018x}");
}

/// The double-fault path. Runs on IST1, so it is safe even when the interrupted
/// stack is unusable.
fn double_fault(frame: &TrapFrame) -> ! {
    emit(format_args!("\x1b[41;97m *** DOUBLE FAULT *** \x1b[0m\n"));
    dump(frame);
    #[cfg(feature = "qtest-double-fault")]
    {
        crate::kprintln!("QTEST: double fault diagnostic");
        cpu::isa_debug_exit(cpu::QTEST_DOUBLE_FAULT);
        cpu::halt_loop();
    }
    #[cfg(not(feature = "qtest-double-fault"))]
    panic!("double fault");
}

/// Machine-check exceptions are unrecoverable without a bank decoder.
fn machine_check(frame: &TrapFrame) -> ! {
    emit(format_args!("\x1b[41;97m *** MACHINE CHECK *** \x1b[0m\n"));
    dump(frame);
    panic!("machine check");
}

/// Write through the console, falling back to raw serial when the console lock
/// is unavailable (for example during an NMI inside a console write).
fn emit(args: fmt::Arguments<'_>) {
    if !console::panic_write(args) {
        let mut port = serial::SerialPort::com1();
        let _ = port.write_fmt(args);
    }
}

/// Deliberately load an unmapped canonical stack pointer and push to it.
///
/// The resulting `#PF` cannot be delivered on the broken stack, so the CPU
/// raises `#DF` on IST1. Used only by the `qtest-double-fault` build.
#[cfg(feature = "qtest-double-fault")]
pub fn raise_double_fault() -> ! {
    // SAFETY: this intentionally faults. 0x7000_0000_0000 is canonical and is
    // not mapped by the kernel's page tables; the #DF handler runs on IST1 and
    // exits QEMU. The asm block never returns.
    unsafe {
        core::arch::asm!("mov rsp, 0x700000000000", "push rax", options(noreturn),);
    }
}

/// Dump the trap frame, using the console when possible and serial otherwise.
fn dump(frame: &TrapFrame) {
    let written = console::try_with(|console| {
        let _ = frame.write_debug(console);
    })
    .is_some();
    if !written {
        let mut port = serial::SerialPort::com1();
        let _ = frame.write_debug(&mut port);
    }
}
