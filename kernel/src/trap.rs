//! Common interrupt dispatcher.
//!
//! The assembly stubs in `arch/isr_stubs.s` present every vector through the
//! same [`TrapFrame`]. This module classifies the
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
use centaur_log::warn;
use centaur_trace::events;

use crate::hoofprint::trace;
use crate::{apic, console, cpu, input, mm, pci, percpu, sched, serial, smp, timer};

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
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let breakpoints = BREAKPOINTS.load(Ordering::Acquire);
    cpu::int3();
    let breakpoint_ok = BREAKPOINTS.load(Ordering::Acquire) == breakpoints + 1;
    if breakpoint_ok {
        crate::kqtest!("QTEST: int3 ok");
    }

    let divide_errors = DIVIDE_ERRORS.load(Ordering::Acquire);
    EXPECT_DIVIDE_ERROR.store(true, Ordering::Release);
    cpu::int0();
    let divide_ok = DIVIDE_ERRORS.load(Ordering::Acquire) == divide_errors + 1
        && !EXPECT_DIVIDE_ERROR.load(Ordering::Acquire);
    if divide_ok {
        crate::kqtest!("QTEST: divide-error caught");
    }
    breakpoint_ok && divide_ok
}

/// The Rust side of the common assembly entry.
#[no_mangle]
pub extern "C" fn trap_dispatch(frame: &mut TrapFrame) {
    crate::sched::consume_previous();
    // A killed process must not resume user code. The check runs for every
    // trap that interrupted ring 3, before the vector handler can return.
    if frame.is_user() && crate::process::kill_pending() {
        sched::exit_current();
    }
    let vector = frame.vector as u8;
    crate::hoofprint::trace_trap(vector, frame);
    // A usercopy may fault with SMAP's AC flag set. Clear it before any Rust
    // handler touches kernel memory so AC cannot leak into interrupt context.
    if cpu::smap_enabled() {
        cpu::clear_ac();
    }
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
        7 => {
            // First use of the FPU by a user thread: allocate and initialise its
            // save area, then retry the instruction. A ring-0 #NM is a kernel
            // bug because the kernel target is soft-float.
            if !frame.is_user() || !crate::fpu::handle_nm() {
                fatal(frame, "device-not-available (#NM)");
            }
        }
        2 => {
            if smp::panic_stop_requested() {
                smp::stop_self();
            }
            // The only other NMI source is the TLB shootdown: it must work
            // even when the target is inside an allocator critical section
            // with interrupts disabled, so it is delivered as an NMI.
            mm::tlb::handle_ipi();
        }
        8 => double_fault(frame),
        13 => general_protection(frame),
        14 => page_fault(frame),
        18 => machine_check(frame),
        // Timer and APIC vectors are configured by `apic`/`timer`.
        0x40 => {
            // EOI before a possible context switch: the next tick must not be
            // blocked while another thread runs.
            apic::eoi();
            // Only the BSP owns the global clock and the PS/2 controller.
            if percpu::cpu_index() == percpu::BOOT_CPU {
                timer::on_tick();
                input::on_tick();
            }
            sched::on_tick();
        }
        smp::IPI_RESCHEDULE => {
            apic::eoi();
            smp::resched_ipi();
            sched::preempt_now();
        }
        smp::IPI_TLB => {
            mm::tlb::handle_ipi();
            apic::eoi();
        }
        smp::IPI_CALL => {
            apic::eoi();
            smp::handle_call_ipi();
        }
        0x21 => {
            // IRQ1 from the 8042 keyboard controller.
            input::on_irq();
            apic::eoi();
        }
        0x50..=0x5F => {
            if !pci::dispatch_vector(vector) {
                fatal(frame, "unhandled device interrupt");
            }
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
///
/// A faulting instruction that appears in the exception table is redirected to
/// its fixup; a demand-zero user page is mapped and the instruction retried.
/// Anything else is fatal.
fn page_fault(frame: &mut TrapFrame) {
    let cr2 = cpu::read_cr2();
    trace!(
        events::PAGE_FAULT,
        cr2 as u32,
        frame.error as u32,
        frame.rip as u32
    );
    // Demand-zero must run before the exception-table lookup: a first write to
    // an anonymous VMA is also a faulting instruction inside `copy_to_user`.
    // A real user thread resolves the fault in its own process's address space;
    // the global `CURRENT` space is only for the kernel self-test.
    if crate::process::handle_current_fault(cr2, frame.error & 2 != 0) {
        return;
    }
    if mm::address_space::handle_page_fault(cr2, frame.error & 2 != 0) {
        return;
    }
    #[cfg(feature = "qtest-stress")]
    if crate::stress::tlb_probe_fault(cr2) {
        crate::stress::tlb_probe_handled();
        crate::thread::exit_current();
    }
    if let Some(handler) = crate::extable::lookup(frame.rip) {
        frame.rip = handler;
        return;
    }
    #[cfg(feature = "qtest-negative")]
    if crate::negative::handle_page_fault(frame) {
        return;
    }
    #[cfg(feature = "qtest-r4")]
    if frame.is_user() && crate::r4test::is_probe(cr2) {
        crate::r4test::fault();
    }
    if frame.cs & 3 == 3 {
        user_fault(frame, cr2);
    }
    if mm::stack::is_guard(cr2) {
        stack_overflow(frame, cr2);
    }
    #[cfg(feature = "qtest-ro-page")]
    if mm::paging::is_ro_probe(cr2) {
        crate::kqtest!(
            "QTEST: ro page fault error={:#x} present={} write={} user={}",
            frame.error,
            frame.error & 1 != 0,
            frame.error & 2 != 0,
            frame.error & 4 != 0,
        );
        cpu::isa_debug_exit(cpu::QTEST_RO_PAGE);
        cpu::halt_loop();
    }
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

/// A general-protection fault. The copy routines also register `.ex_table`
/// entries here in case a non-canonical pointer slips past validation.
fn general_protection(frame: &mut TrapFrame) {
    if let Some(handler) = crate::extable::lookup(frame.rip) {
        frame.rip = handler;
        return;
    }
    fatal(frame, "general protection");
}

/// A page fault raised while CPL 3 was running.
///
/// User faults are not kernel panics: the process is killed with `SIGSEGV` and
/// the scheduler runs something else. This is both correct isolation behaviour
/// and what the MG 12.1 SMEP/user-access negative tests assert.
fn user_fault(frame: &TrapFrame, cr2: u64) -> ! {
    #[cfg(feature = "qtest-negative")]
    crate::kqtest!(
        "QTEST: user page fault pid={} cr2={:#x} rip={:#x} error={:#x}",
        crate::process::getpid(),
        cr2,
        frame.rip,
        frame.error,
    );
    warn!(
        target: "fault",
        "user pid {} fault at {:#x} (rip {:#x}, error {:#x}); killing with SIGSEGV",
        crate::process::getpid(),
        cr2,
        frame.rip,
        frame.error,
    );
    crate::process::exit_current(-crate::process::SIGSEGV)
}

/// Report an overflow onto an unmapped kernel-stack guard page.
fn stack_overflow(frame: &TrapFrame, cr2: u64) -> ! {
    emit(format_args!(
        "\x1b[41;97m *** KERNEL STACK OVERFLOW *** \x1b[0m\n"
    ));
    emit(format_args!("  guard page fault at cr2={cr2:#018x}\n"));
    emit(format_args!("  rip={:#018x}\n", frame.rip));
    dump(frame);
    crate::kqtest!("QTEST: stack overflow");
    #[cfg(feature = "qtest-stack-overflow")]
    {
        cpu::isa_debug_exit(cpu::QTEST_STACK_OVERFLOW);
        cpu::halt_loop();
    }
    #[cfg(not(feature = "qtest-stack-overflow"))]
    panic!("stack overflow at {cr2:#018x}");
}

/// The double-fault path. Runs on IST1, so it is safe even when the interrupted
/// stack is unusable.
fn double_fault(frame: &TrapFrame) -> ! {
    let cr2 = cpu::read_cr2();
    if mm::stack::is_guard(cr2) {
        stack_overflow(frame, cr2);
    }
    emit(format_args!("\x1b[41;97m *** DOUBLE FAULT *** \x1b[0m\n"));
    dump(frame);
    #[cfg(feature = "qtest-double-fault")]
    {
        crate::kqtest!("QTEST: double fault diagnostic");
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

/// Deliberately invoke the double-fault gate.
///
/// Phase 2 corrupted `RSP` to force a real double fault. With `#PF` on IST4
/// (needed for the stack-overflow diagnostic), a bad stack pointer produces a
/// normal page fault instead. `int 8` enters the same gate on IST1 with the
/// architectural error code, which is what this test is checking.
#[cfg(feature = "qtest-double-fault")]
pub fn raise_double_fault() -> ! {
    cpu::int8();
    cpu::halt_loop();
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
