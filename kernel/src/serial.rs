//! 16550 UART driver for the COM ports.
//!
//! The driver is polled: writes wait for the transmit holding register to be
//! empty (LSR bit 5, THRE) and reads check the data-ready bit (LSR bit 0)
//! before touching the receive buffer. The FIFOs are enabled and cleared during
//! [`SerialPort::init`], so a burst of bytes can be received while the CPU is
//! busy printing.
//!
//! This is intentionally a small, blocking driver: it is used for early boot
//! logging before interrupts and the scheduler exist.

use core::fmt;

/// Base I/O port of the first COM port (COM1).
const COM1: u16 = 0x3F8;

/// Transmit holding register empty (LSR bit 5).
const LSR_THRE: u8 = 1 << 5;
/// Data ready (LSR bit 0).
const LSR_DATA_READY: u8 = 1 << 0;

/// A polled 16550 UART.
pub struct SerialPort {
    base: u16,
}

impl SerialPort {
    /// Construct a driver for the UART at `base`.
    pub const fn new(base: u16) -> Self {
        Self { base }
    }

    /// Construct a driver for COM1.
    pub const fn com1() -> Self {
        Self::new(COM1)
    }

    /// Initialise the UART for 115200 baud, 8 data bits, no parity, one stop
    /// bit, with both FIFOs enabled and cleared.
    pub fn init(&mut self) {
        self.write_reg(1, 0x00); // Disable UART interrupts; this driver polls.
        self.write_reg(3, 0x80); // Enable DLAB to program the divisor.
        self.write_reg(0, 0x01); // Divisor low byte: 115200 baud.
        self.write_reg(1, 0x00); // Divisor high byte.
        self.write_reg(3, 0x03); // 8 data bits, no parity, one stop bit.
        self.write_reg(2, 0xC7); // Enable + clear RX/TX FIFOs, 14-byte trigger.
        self.write_reg(4, 0x0B); // DTR, RTS, and OUT2 (interrupt line) asserted.
    }

    /// Return `true` if a received byte is waiting in the RX FIFO.
    pub fn rx_ready(&mut self) -> bool {
        self.read_reg(5) & LSR_DATA_READY != 0
    }

    /// Read one byte if one is available, otherwise return `None`.
    pub fn try_read_byte(&mut self) -> Option<u8> {
        if self.rx_ready() {
            Some(self.read_reg(0))
        } else {
            None
        }
    }

    /// Read one byte, blocking until the RX FIFO has data.
    ///
    /// Kept as the natural blocking counterpart to [`Self::try_read_byte`] for
    /// the future interactive shell; early boot only polls.
    #[allow(dead_code)] // Used by the future shell; early boot only polls.
    pub fn read_byte(&mut self) -> u8 {
        while !self.rx_ready() {
            core::hint::spin_loop();
        }
        self.read_reg(0)
    }

    /// Write one byte, blocking until the transmit holding register is empty.
    pub fn write_byte(&mut self, byte: u8) {
        while self.read_reg(5) & LSR_THRE == 0 {
            core::hint::spin_loop();
        }
        self.write_reg(0, byte);
    }

    /// Read a UART register at `offset`.
    fn read_reg(&self, offset: u16) -> u8 {
        let value: u8;
        // SAFETY: `offset` indexes one of the eight registers of the UART at
        // `self.base`, a fixed, valid COM port address. `in` does not access
        // memory and does not change the stack.
        unsafe {
            core::arch::asm!(
                "in al, dx",
                in("dx") self.base + offset,
                out("al") value,
                options(nomem, nostack, preserves_flags),
            );
        }
        value
    }

    /// Write a UART register at `offset`.
    fn write_reg(&mut self, offset: u16, value: u8) {
        // SAFETY: `offset` indexes one of the eight registers of the UART at
        // `self.base`, a fixed, valid COM port address. `out` does not access
        // memory and does not change the stack.
        unsafe {
            core::arch::asm!(
                "out dx, al",
                in("dx") self.base + offset,
                in("al") value,
                options(nomem, nostack, preserves_flags),
            );
        }
    }
}

impl fmt::Write for SerialPort {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            self.write_byte(byte);
        }
        Ok(())
    }
}
