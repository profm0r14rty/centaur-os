//! CentaurOS userland runtime: the process entry point, raw system-call
//! wrappers, and formatted console output.
//!
//! Every user program links this crate (directly or transitively). It provides
//! [`_start`], which reads the process entry state and calls the program's
//! `user_main`; the raw syscall stubs under [`sys`]; the [`println!`] macro;
//! and a panic handler that prints and exits.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

use core::fmt::{self, Write};

use centaur_abi::Syscall;

// The user program's entry point, provided by the binary that links this crate.
extern "C" {
    fn user_main();
}

/// The process entry point, reached from the kernel's ring-3 trampoline.
///
/// `RSP` points at `argc`; the loader has already laid out `argv`, `envp`, and
/// the auxiliary vector above it. We ignore them for now and hand straight to
/// [`user_main`].
#[no_mangle]
pub extern "C" fn _start() -> ! {
    // SAFETY: the binary that links this crate is required to define
    // `user_main`; it is a plain function call into user code.
    unsafe { user_main() };
    exit(0)
}

/// Raw system-call instruction.
///
/// `rax` holds the number, `rdi rsi rdx r10 r8 r9` the six argument words, and
/// the result is returned in `rax`. `rcx`/`r11` are clobbered by the CPU.
#[inline]
unsafe fn syscall(number: u64, args: [u64; 6]) -> u64 {
    let [a0, a1, a2, a3, a4, a5] = args;
    let result: u64;
    // SAFETY: `syscall` is the architecturally defined system-call instruction;
    // it cannot fault for a well-formed number and arguments, and the kernel
    // validates any pointers it receives.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number => result,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") a3,
            in("r8") a4,
            in("r9") a5,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    result
}

/// System-call wrappers.
pub mod sys {
    use super::{syscall, Syscall};
    use centaur_abi::{FileStat, Timespec};

    /// Write `bytes` to the kernel debug console. Returns the byte count or a
    /// negative errno.
    pub fn debug_write(bytes: &[u8]) -> i64 {
        // SAFETY: the syscall is safe to issue; the kernel validates `bytes`.
        unsafe {
            syscall(
                Syscall::DebugWrite.number(),
                [bytes.as_ptr() as u64, bytes.len() as u64, 0, 0, 0, 0],
            ) as i64
        }
    }

    /// Terminate the process with `status`. Never returns.
    pub fn exit(status: i32) -> ! {
        // SAFETY: the syscall is safe to issue.
        unsafe {
            syscall(Syscall::Exit.number(), [status as u64, 0, 0, 0, 0, 0]);
        }
        loop {}
    }

    /// Yield the CPU to the scheduler.
    pub fn yield_now() {
        // SAFETY: the syscall is safe to issue.
        unsafe {
            syscall(Syscall::Yield.number(), [0; 6]);
        }
    }

    /// Sleep for the duration in `timespec`.
    pub fn nanosleep(timespec: &Timespec) -> i64 {
        // SAFETY: the syscall is safe to issue; the kernel validates the pointer.
        unsafe {
            syscall(
                Syscall::Nanosleep.number(),
                [timespec as *const Timespec as u64, 0, 0, 0, 0, 0],
            ) as i64
        }
    }

    /// Return the calling process identifier.
    pub fn getpid() -> u64 {
        // SAFETY: the syscall is safe to issue.
        unsafe { syscall(Syscall::GetPid.number(), [0; 6]) }
    }

    /// Open `path` relative to directory capability `dir`.
    ///
    /// Returns a new file-capability handle or a negative errno. `rights` is
    /// the mask requested from the directory capability; the kernel attenuates
    /// it, so a handle can never gain rights its parent directory lacks.
    pub fn open_at(dir: u64, path: &[u8], flags: u32, rights: u64) -> i64 {
        // SAFETY: the syscall is safe to issue; the kernel validates `path`.
        unsafe {
            syscall(
                Syscall::OpenAt.number(),
                [
                    dir,
                    path.as_ptr() as u64,
                    path.len() as u64,
                    flags as u64,
                    rights,
                    0,
                ],
            ) as i64
        }
    }

    /// Read up to `buffer.len()` bytes from a file capability.
    pub fn read(handle: u64, buffer: &mut [u8]) -> i64 {
        // SAFETY: the syscall is safe to issue; the kernel validates `buffer`.
        unsafe {
            syscall(
                Syscall::Read.number(),
                [
                    handle,
                    buffer.as_mut_ptr() as u64,
                    buffer.len() as u64,
                    0,
                    0,
                    0,
                ],
            ) as i64
        }
    }

    /// Write all of `data` to a file capability.
    pub fn write(handle: u64, data: &[u8]) -> i64 {
        // SAFETY: the syscall is safe to issue; the kernel validates `data`.
        unsafe {
            syscall(
                Syscall::Write.number(),
                [handle, data.as_ptr() as u64, data.len() as u64, 0, 0, 0],
            ) as i64
        }
    }

    /// Seek a file capability. `whence` is one of `SEEK_SET`, `SEEK_CUR`, or
    /// `SEEK_END`.
    pub fn seek(handle: u64, offset: i64, whence: u32) -> i64 {
        // SAFETY: the syscall is safe to issue.
        unsafe {
            syscall(
                Syscall::Seek.number(),
                [handle, offset as u64, whence as u64, 0, 0, 0],
            ) as i64
        }
    }

    /// Read metadata for a file capability.
    pub fn stat(handle: u64, stat: &mut FileStat) -> i64 {
        // SAFETY: the syscall is safe to issue; the kernel writes at most a
        // `FileStat` into the provided object.
        unsafe {
            syscall(
                Syscall::Stat.number(),
                [handle, stat as *mut FileStat as u64, 0, 0, 0, 0],
            ) as i64
        }
    }

    /// Read one directory entry. The kernel writes a
    /// `DirEntryHeader` followed by the name into `buffer`, and returns the
    /// next cursor (zero at end-of-directory).
    pub fn readdir(handle: u64, cursor: u64, buffer: &mut [u8]) -> i64 {
        // SAFETY: the syscall is safe to issue; the kernel bounds the copy by
        // `buffer.len()`.
        unsafe {
            syscall(
                Syscall::Readdir.number(),
                [
                    handle,
                    cursor,
                    buffer.as_mut_ptr() as u64,
                    buffer.len() as u64,
                    0,
                    0,
                ],
            ) as i64
        }
    }

    /// Create a CentaurFS snapshot. The handle must grant READ|WRITE.
    pub fn snapshot_create(root: u64, name: &[u8]) -> i64 {
        // SAFETY: the syscall is safe to issue; the kernel validates `name`.
        unsafe {
            syscall(
                Syscall::SnapshotCreate.number(),
                [root, name.as_ptr() as u64, name.len() as u64, 0, 0, 0],
            ) as i64
        }
    }

    /// List CentaurFS snapshots as newline-separated names.
    pub fn snapshot_list(root: u64, buffer: &mut [u8]) -> i64 {
        // SAFETY: the syscall is safe to issue; the kernel bounds the copy.
        unsafe {
            syscall(
                Syscall::SnapshotList.number(),
                [
                    root,
                    buffer.as_mut_ptr() as u64,
                    buffer.len() as u64,
                    0,
                    0,
                    0,
                ],
            ) as i64
        }
    }

    /// Roll CentaurFS back to a snapshot.
    pub fn snapshot_rollback(root: u64, name: &[u8]) -> i64 {
        // SAFETY: the syscall is safe to issue; the kernel validates `name`.
        unsafe {
            syscall(
                Syscall::SnapshotRollback.number(),
                [root, name.as_ptr() as u64, name.len() as u64, 0, 0, 0],
            ) as i64
        }
    }

    /// Delete a CentaurFS snapshot.
    pub fn snapshot_delete(root: u64, name: &[u8]) -> i64 {
        // SAFETY: the syscall is safe to issue; the kernel validates `name`.
        unsafe {
            syscall(
                Syscall::SnapshotDelete.number(),
                [root, name.as_ptr() as u64, name.len() as u64, 0, 0, 0],
            ) as i64
        }
    }
}

/// Terminate the process with `status`.
pub fn exit(status: i32) -> ! {
    sys::exit(status)
}

/// Yield the CPU to the scheduler.
pub fn yield_now() {
    sys::yield_now()
}

/// Write formatted output to the debug console.
pub fn print_args(args: fmt::Arguments<'_>) {
    let mut console = Console;
    let _ = console.write_fmt(args);
}

struct Console;

impl Write for Console {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        sys::debug_write(text.as_bytes());
        Ok(())
    }
}

/// Print a formatted line to the debug console.
#[macro_export]
macro_rules! println {
    () => { $crate::print_args(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::print_args(format_args!("{}\n", format_args!($($arg)*))) };
}

/// The panic handler: print the message and exit non-zero.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = write!(&mut Console, "panic: {}\n", info);
    exit(1)
}
