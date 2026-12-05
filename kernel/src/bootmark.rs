//! Allocation-free, lock-free boot checkpoints for QEMU test builds.
//!
//! The checkpoints deliberately bypass the console, logger, and locks: they are
//! used to find where a boot stops before those subsystems (or the IDT) are
//! usable. Output goes straight to COM1 with polled port I/O.
//!
//! The [`bootstep!`](crate::bootstep) macro expands to nothing unless the
//! `qtest-checkpoints` feature is enabled, so normal builds are unaffected.

use core::fmt::{self, Write as _};

/// COM1 data port.
const COM1_DATA: u16 = 0x3F8;
/// COM1 line-status port.
const COM1_LSR: u16 = 0x3FD;
/// Transmit-holding-register-empty bit in the line-status register.
const LSR_THRE: u8 = 1 << 5;

/// Write one byte directly to COM1, waiting for the transmitter.
#[inline]
pub fn put_byte(byte: u8) {
    loop {
        let status: u8;
        // SAFETY: COM1's line-status register is a fixed, valid port. `in`
        // does not access memory or change the stack.
        unsafe {
            core::arch::asm!(
                "in al, dx",
                in("dx") COM1_LSR,
                out("al") status,
                options(nomem, nostack, preserves_flags),
            );
        }
        if status & LSR_THRE != 0 {
            break;
        }
        core::hint::spin_loop();
    }
    // SAFETY: COM1's data register is a fixed, valid port. `out` does not
    // access memory or change the stack.
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") COM1_DATA,
            in("al") byte,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Write a string directly to COM1.
pub fn put_str(text: &str) {
    for byte in text.bytes() {
        put_byte(byte);
    }
}

/// Write `value` as lowercase hexadecimal.
#[cfg(feature = "checkpoints")]
pub fn put_hex(value: u64) {
    let mut started = false;
    for shift in (0..16).rev() {
        let digit = ((value >> (shift * 4)) & 0xF) as u8;
        if digit != 0 {
            started = true;
        }
        if started || shift == 0 {
            let character = if digit < 10 {
                b'0' + digit
            } else {
                b'a' + (digit - 10)
            };
            put_byte(character);
        }
    }
}

/// Write `value` in decimal.
#[cfg(feature = "checkpoints")]
pub fn put_dec(mut value: u64) {
    let mut buffer = [0u8; 20];
    let mut index = buffer.len();
    loop {
        index -= 1;
        buffer[index] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    for byte in &buffer[index..] {
        put_byte(*byte);
    }
}

/// A [`fmt::Write`] sink over COM1 used by the early exception handler.
struct RawSerial;

impl fmt::Write for RawSerial {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        put_str(text);
        Ok(())
    }
}

/// Emit one checkpoint line: `BOOTSTEP <n> <name>`.
#[cfg(feature = "checkpoints")]
pub fn checkpoint(number: u32, name: &str) {
    put_str("BOOTSTEP ");
    put_dec(u64::from(number));
    put_byte(b' ');
    put_str(name);
    put_str("\r\n");
}

/// Print an early exception in a form that survives a dead console.
#[no_mangle]
pub extern "C" fn early_exception(vector: u64, error: u64, rip: u64, cr2: u64) -> ! {
    let _ = write!(
        RawSerial,
        "\r\nEARLY EXCEPTION vector={:#x} error={:#x} rip={:#x} cr2={:#x}\r\n",
        vector, error, rip, cr2,
    );
    loop {
        // SAFETY: `cli`/`hlt` only stop this CPU; both are valid in ring 0.
        unsafe {
            core::arch::asm!("cli", "hlt", options(nomem, nostack, preserves_flags));
        }
    }
}

/// Emit `BOOTSTEP <n> <name>` when the checkpoint feature is enabled.
#[macro_export]
macro_rules! bootstep {
    ($number:expr, $name:expr) => {{
        #[cfg(feature = "checkpoints")]
        $crate::bootmark::checkpoint($number, $name);
    }};
}

/// Print a `QTEST:` marker only in self-test builds.
///
/// The format string is compiled out of product images, so no test marker
/// literal survives in the shipped kernel.
#[macro_export]
macro_rules! kqtest {
    ($($arg:tt)*) => {{
        #[cfg(feature = "selftest")]
        $crate::kprintln!($($arg)*);
    }};
}
