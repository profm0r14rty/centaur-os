//! Kernel panic handler and frame-pointer backtrace.
//!
//! The handler writes a red banner, the panic message, its source location, the
//! CPU id, and a bounded frame-pointer walk to every active console sink. It
//! then disables interrupts, asks QEMU to exit with the panic status (a no-op
//! when `isa-debug-exit` is not attached), and halts.
//!
//! Re-entering the panic handler (a panic while printing) does not recurse: an
//! atomic flag sends the second entry straight to the halt loop.

use core::fmt;
use core::fmt::Write as _;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::{console, cpu, hoofprint, serial};
use centaur_trace::events;

/// Set on the first panic; a second panic halts without printing.
static PANICKING: AtomicBool = AtomicBool::new(false);

/// Maximum number of frames printed by the backtrace walk.
const MAX_FRAMES: usize = 32;

/// Kernel panic entry point.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    if PANICKING.swap(true, Ordering::AcqRel) {
        // A panic inside the panic path must not recurse.
        cpu::halt_loop();
    }

    cpu::disable_interrupts();
    // A splash must never hide the panic banner. This clears the mark, hands
    // the framebuffer back to the console, and is a no-op when no splash ran.
    crate::splash::abort();
    // Freeze the other CPUs before printing so their output (and their use of
    // shared state) cannot interleave with the dump. NMI is the only delivery
    // that reaches a CPU with interrupts disabled.
    crate::smp::stop_others();

    emit(format_args!("\x1b[41;97m *** KERNEL PANIC *** \x1b[0m\n"));
    emit(format_args!("PANIC: {}\n", info.message()));
    if let Some(location) = info.location() {
        emit(format_args!(
            "  at {}:{}:{}\n",
            location.file(),
            location.line(),
            location.column()
        ));
    } else {
        emit(format_args!("  at <unknown location>\n"));
    }
    emit(format_args!("  cpu: {}\n", cpu::id()));
    emit(format_args!("BACKTRACE:\n"));
    backtrace();

    // Flight recorder: always add a panic marker, then dump the newest records
    // per CPU. Nothing here allocates or takes a lock; the console writer falls
    // back to raw serial if the console lock is unavailable.
    hoofprint::record_now(events::PANIC, [1, 0, 0]);
    let mut writer = PanicWriter;
    let _ = hoofprint::dump_panic(&mut writer, 64);
    crate::crash::capture(info);

    // Give the host monitor time to capture the panic screen in the
    // `splash-panic` qtest. This is compiled out of every other build.
    #[cfg(feature = "qtest-splash-panic")]
    crate::splash::hold_ms(3_000);

    cpu::disable_interrupts();
    // Product images must never program the QEMU test port. Only a qtest build
    // (which always enables `qtest`) reports the panic to the harness.
    #[cfg(feature = "qtest")]
    cpu::isa_debug_exit(cpu::QTEST_PANIC);
    cpu::halt_loop();
}

/// Write to the console, falling back to raw serial if the console lock is
/// busy or the console has not been installed yet.
fn emit(args: fmt::Arguments<'_>) {
    if !console::panic_write(args) {
        let mut port = serial::SerialPort::com1();
        let _ = port.write_fmt(args);
    }
}

/// A `fmt::Write` that funnels each fragment through [`emit`].
struct PanicWriter;

impl fmt::Write for PanicWriter {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        emit(format_args!("{text}"));
        Ok(())
    }
}

/// Walk the frame-pointer chain, validating every link against the stack
/// captured at kernel entry.
fn backtrace() {
    let rsp = cpu::read_rsp();
    let stack_top = cpu::stack_top();
    if stack_top == 0 || rsp >= stack_top {
        emit(format_args!("  <stack bounds unavailable>\n"));
        return;
    }

    let mut frame = cpu::read_rbp();
    for index in 0..MAX_FRAMES {
        // A valid frame must be 8-byte aligned, above the current stack
        // pointer, and leave room for the saved RBP and return address.
        if frame < rsp || frame % 8 != 0 || frame >= stack_top {
            break;
        }
        let Some(frame_end) = frame.checked_add(16) else {
            break;
        };
        if frame_end > stack_top {
            break;
        }

        // SAFETY: the bounds checks above prove that both 8-byte reads stay
        // inside the kernel stack captured at entry. Frame pointers are
        // enabled for the whole kernel by the target specification.
        let (next, return_address) = unsafe {
            let next = core::ptr::read(frame as *const u64);
            let return_address = core::ptr::read((frame + 8) as *const u64);
            (next, return_address)
        };

        if return_address == 0 {
            break;
        }
        emit(format_args!("  #{index:02} {return_address:#018x}\n"));
        if next <= frame {
            break;
        }
        frame = next;
    }
}
