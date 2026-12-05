//! Console multiplexer.
//!
//! Every formatted write goes to all active sinks. Serial is always present
//! (it is the only sink available before Limine's framebuffer is validated);
//! the framebuffer is attached once it has been checked.
//!
//! The global console lives behind an [`IrqSpinLock`], so logging from an
//! interrupt handler cannot interleave with a foreground write. The panic path
//! uses [`panic_write`], which tries the same lock without spinning and falls
//! back to serial if the lock is unavailable.

use core::fmt::{self, Write};

use centaur_lock::IrqSpinLock;

use crate::fb::FbConsole;
use crate::serial::SerialPort;

/// A console that writes to serial and, when available, the framebuffer.
pub struct Console {
    serial: SerialPort,
    fb: Option<FbConsole>,
    serial_enabled: bool,
    fb_enabled: bool,
}

impl Console {
    /// Create a serial-only console.
    pub fn new(serial: SerialPort) -> Self {
        Self {
            serial,
            fb: None,
            serial_enabled: true,
            fb_enabled: true,
        }
    }

    /// Attach (or detach) a framebuffer console.
    pub fn set_fb(&mut self, fb: Option<FbConsole>) {
        self.fb = fb;
    }

    /// Select which sinks receive output.
    pub fn set_sinks(&mut self, serial: bool, fb: bool) {
        self.serial_enabled = serial;
        self.fb_enabled = fb;
    }

    /// Enlarge framebuffer glyphs for the photo-readable log.
    pub fn set_fb_scale(&mut self, scale: usize) {
        if let Some(fb) = &mut self.fb {
            fb.set_scale(scale);
        }
    }

    /// Force the white-on-black photo palette.
    pub fn set_photo(&mut self, photo: bool) {
        if let Some(fb) = &mut self.fb {
            fb.set_photo(photo);
        }
    }

    /// Hand the framebuffer back to the text console after a splash.
    ///
    /// `clear` selects the console background. The panic path keeps the
    /// backdrop that the panic handler painted.
    pub fn resume_from_splash(&mut self, clear: bool) {
        if let Some(fb) = &mut self.fb {
            fb.reset_view(clear);
        }
    }

    /// Borrow the serial port, for example to poll for received bytes.
    pub fn serial_mut(&mut self) -> &mut SerialPort {
        &mut self.serial
    }

    /// Return framebuffer dimensions as `(width, height, cols, rows)`, if one
    /// is attached.
    pub fn fb_geometry(&self) -> Option<(usize, usize, usize, usize)> {
        self.fb
            .as_ref()
            .map(|fb| (fb.width(), fb.height(), fb.cols(), fb.rows()))
    }

    /// Write a string to every active sink.
    pub fn write_str(&mut self, text: &str) {
        if self.serial_enabled {
            let _ = self.serial.write_str(text);
        }
        // While the splash owns the screen the framebuffer stays untouched.
        // The logger has already copied the record into the kernel ring, and
        // serial is independent, so nothing is lost.
        if self.fb_enabled && !crate::splash::fb_suppressed() {
            if let Some(fb) = &mut self.fb {
                fb.write_str(text);
            }
        }
    }

    /// Write raw bytes to every active sink.
    ///
    /// The serial port receives every byte verbatim. The framebuffer only
    /// renders text, so bytes that do not form a UTF-8 sequence are dropped
    /// there (serial is authoritative). This is the backend for the
    /// `debug_write` syscall.
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        if self.serial_enabled {
            for &byte in bytes {
                self.serial.write_byte(byte);
            }
        }
        if self.fb_enabled && !crate::splash::fb_suppressed() {
            if let Some(fb) = &mut self.fb {
                if let Ok(text) = core::str::from_utf8(bytes) {
                    fb.write_str(text);
                }
            }
        }
    }
}

impl fmt::Write for Console {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        Console::write_str(self, text);
        Ok(())
    }
}

/// The global console, installed by [`init`].
static CONSOLE: IrqSpinLock<Option<Console>> = IrqSpinLock::new(None);

/// Install the global console. Called once from `kmain`.
pub fn init(console: Console) {
    *CONSOLE.lock() = Some(console);
}

/// Select the console sinks at runtime.
///
/// The product PID 1 uses this after reading `/etc/boot.toml`. Returns `false`
/// when no console has been installed yet.
pub fn set_sinks(serial: bool, framebuffer: bool) -> bool {
    with(|console| console.set_sinks(serial, framebuffer)).is_some()
}

/// Run `f` with exclusive access to the console, if it has been installed.
///
/// Returns `None` when no console exists yet.
pub fn with<R>(f: impl FnOnce(&mut Console) -> R) -> Option<R> {
    let mut guard = CONSOLE.lock();
    guard.as_mut().map(f)
}

/// Like [`with`], but never spins. Used by the panic path.
///
/// Returns `None` if the console is not installed or the lock is busy.
pub fn try_with<R>(f: impl FnOnce(&mut Console) -> R) -> Option<R> {
    let mut guard = CONSOLE.try_lock()?;
    guard.as_mut().map(f)
}

/// Write formatted arguments to the global console.
///
/// This is the implementation behind the `kprint!` and `kprintln!` macros.
pub fn write_args(args: fmt::Arguments<'_>) {
    let _ = with(|console| console.write_fmt(args));
}

/// Best-effort write for the panic path.
///
/// Returns `true` if the console was written, or `false` if the console was
/// not installed or its lock was busy. The caller can then fall back to raw
/// serial output.
pub fn panic_write(args: fmt::Arguments<'_>) -> bool {
    try_with(|console| {
        let _ = console.write_fmt(args);
    })
    .is_some()
}

/// Print formatted text to the console without a trailing newline.
#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => {
        $crate::console::write_args(format_args!($($arg)*))
    };
}

/// Print formatted text to the console followed by a newline.
#[macro_export]
macro_rules! kprintln {
    () => {
        $crate::console::write_args(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::console::write_args(format_args!("{}\n", format_args!($($arg)*)))
    };
}
