//! Minimal polled 16550 UART driver for the COM ports, used for early boot
//! logging over serial.

use core::fmt;

/// Base I/O port of the first COM port (COM1).
const COM1: u16 = 0x3F8;

/// A minimal polled 16550 UART.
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
    /// bit, with FIFOs enabled.
    pub fn init(&mut self) {
        self.write_reg(1, 0x00); // Disable interrupts.
        self.write_reg(3, 0x80); // Enable DLAB to set the baud-rate divisor.
        self.write_reg(0, 0x01); // Divisor low byte (115200 baud).
        self.write_reg(1, 0x00); // Divisor high byte.
        self.write_reg(3, 0x03); // 8 data bits, no parity, one stop bit.
        self.write_reg(2, 0xC7); // Enable and clear FIFOs, 14-byte threshold.
        self.write_reg(4, 0x0B); // RTS/DSR and OUT2 (IRQ line) set.
    }

    /// Write one byte, blocking until the transmit holding register is empty.
    pub fn write_byte(&mut self, byte: u8) {
        while self.read_reg(5) & 0x20 == 0 {
            // Wait for the transmitter to accept another byte.
        }
        self.write_reg(0, byte);
    }

    /// Read a UART register at `offset`.
    fn read_reg(&self, offset: u16) -> u8 {
        let value: u8;
        // SAFETY: `offset` indexes one of the eight registers of the UART at
        // `self.base`, a fixed, valid COM port address.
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
        // `self.base`, a fixed, valid COM port address.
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
