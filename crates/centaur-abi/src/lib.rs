//! Application binary interface (ABI) shared between the Chiron kernel and
//! userland.
//!
//! Keeping these definitions in a tiny, dependency-free crate lets both the
//! kernel and userland link against the same constants and types, and lets the
//! ABI surface be unit-tested on the host.
//!
//! # System-call convention
//!
//! A system call passes its number in `RAX` and its arguments in
//! `RDI, RSI, RDX, R10, R8, R9` (in that order). The result is returned in
//! `RAX` as a signed `i64`: a non-negative value is a success payload and a
//! negative value is `-errno` (see [`Error`]). `RCX` and `R11` are clobbered;
//! every other register is preserved.

#![no_std]

/// The ABI version, bumped whenever the kernel/user boundary changes.
pub const ABI_VERSION: u32 = 3;

/// System-call numbers.
///
/// The numeric values are part of the ABI and must never be reused. The v0 set
/// is defined here; capabilities (`MG 5.4`) and process lifecycle (`MG 5.5`)
/// append to it.
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syscall {
    /// Write `len` bytes from a user buffer to the kernel debug console.
    DebugWrite = 0,
    /// Terminate the calling thread (later: process) with a status code.
    Exit = 1,
    /// Yield the CPU to the scheduler.
    Yield = 2,
    /// Sleep for the requested duration.
    Nanosleep = 3,
    /// Return the calling process identifier.
    GetPid = 4,
    /// Duplicate a capability handle with attenuated rights.
    CapDup = 5,
    /// Drop a capability handle.
    CapDrop = 6,
    /// Query a capability handle's object kind and rights.
    CapInfo = 7,
    /// Spawn a child process from a VMO, transferring a set of capabilities.
    ProcSpawn = 8,
    /// Wait for a child process to exit and reap it.
    Wait = 9,
    /// Terminate a process (requires the `KILL` right).
    Kill = 10,
    /// Create a thread in the current process.
    ThreadCreate = 11,
    /// Read keyboard/mouse events from an `InputDevice` capability.
    InputRead = 12,
}

impl Syscall {
    /// Decode a raw syscall number, or `None` when it is not a known syscall.
    pub const fn from_u64(number: u64) -> Option<Self> {
        match number {
            0 => Some(Self::DebugWrite),
            1 => Some(Self::Exit),
            2 => Some(Self::Yield),
            3 => Some(Self::Nanosleep),
            4 => Some(Self::GetPid),
            5 => Some(Self::CapDup),
            6 => Some(Self::CapDrop),
            7 => Some(Self::CapInfo),
            8 => Some(Self::ProcSpawn),
            9 => Some(Self::Wait),
            10 => Some(Self::Kill),
            11 => Some(Self::ThreadCreate),
            12 => Some(Self::InputRead),
            _ => None,
        }
    }

    /// The raw syscall number.
    pub const fn number(self) -> u64 {
        self as u64
    }
}

/// Error codes returned from a system call as a negative `i64`.
///
/// The values follow the conventional `errno` numbering so a value from
/// another system can be logged or compared unambiguously.
#[repr(i64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Operation not permitted.
    Eperm = 1,
    /// No such file or directory.
    Enoent = 2,
    /// No such process or thread.
    Esrch = 3,
    /// Interrupted system call.
    Eintr = 4,
    /// Input/output error.
    Eio = 5,
    /// Exec format error.
    Enoexec = 8,
    /// Bad file descriptor / bad handle.
    Ebadf = 9,
    /// No child process.
    Echild = 10,
    /// Try again.
    Eagain = 11,
    /// Out of memory.
    Enomem = 12,
    /// Permission denied.
    Eacces = 13,
    /// Bad address.
    Efault = 14,
    /// Device or resource busy.
    Ebusy = 16,
    /// File exists.
    Eexist = 17,
    /// Invalid argument.
    Einval = 22,
    /// No space left on device.
    Enospc = 28,
    /// Resource deadlock avoided.
    Edeadlk = 35,
    /// Function not implemented.
    Enosys = 38,
    /// Operation not supported.
    Enotsup = 95,
}

impl Error {
    /// The positive `errno` value.
    pub const fn errno(self) -> i64 {
        self as i64
    }

    /// Encode as a negative system-call return value (`-errno`).
    pub const fn to_ret(self) -> i64 {
        -(self as i64)
    }

    /// Decode a positive `errno` value, or `None` for an unknown value.
    pub const fn from_errno(errno: i64) -> Option<Self> {
        match errno {
            1 => Some(Self::Eperm),
            2 => Some(Self::Enoent),
            3 => Some(Self::Esrch),
            4 => Some(Self::Eintr),
            5 => Some(Self::Eio),
            8 => Some(Self::Enoexec),
            9 => Some(Self::Ebadf),
            10 => Some(Self::Echild),
            11 => Some(Self::Eagain),
            12 => Some(Self::Enomem),
            13 => Some(Self::Eacces),
            14 => Some(Self::Efault),
            16 => Some(Self::Ebusy),
            17 => Some(Self::Eexist),
            22 => Some(Self::Einval),
            28 => Some(Self::Enospc),
            35 => Some(Self::Edeadlk),
            38 => Some(Self::Enosys),
            95 => Some(Self::Enotsup),
            _ => None,
        }
    }
}

/// Decode a raw system-call return value.
///
/// A non-negative value is the success payload; a negative value is `-errno`.
pub fn decode_ret(ret: i64) -> Result<u64, Error> {
    if ret >= 0 {
        Ok(ret as u64)
    } else {
        match Error::from_errno(-ret) {
            Some(error) => Err(error),
            None => Err(Error::Eio),
        }
    }
}

/// Input event kind: a keyboard transition.
pub const INPUT_EVENT_KEY: u32 = 1;
/// Input event kind: a relative mouse movement.
pub const INPUT_EVENT_MOUSE: u32 = 2;
/// Key event flag: the key was pressed (otherwise released).
pub const INPUT_FLAG_PRESSED: u32 = 1;
/// Key event flag: the key arrived with an `E0` prefix.
pub const INPUT_FLAG_EXTENDED: u32 = 2;

/// One event returned by [`Syscall::InputRead`].
///
/// For a key event `code` is the logical key, `flags` carries
/// [`INPUT_FLAG_PRESSED`]/[`INPUT_FLAG_EXTENDED`], and `x`/`y` are zero. For a
/// mouse event `code` holds the button bits, `x`/`y` the signed movement, and
/// flags bit 0/1 the X/Y overflow indicators.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputEvent {
    /// [`INPUT_EVENT_KEY`] or [`INPUT_EVENT_MOUSE`].
    pub kind: u32,
    /// Key code or mouse button bits.
    pub code: u32,
    /// Mouse X delta (zero for keys).
    pub x: i32,
    /// Mouse Y delta (zero for keys).
    pub y: i32,
    /// Press/extended/overflow flags.
    pub flags: u32,
    /// Reserved for future use; must be zero.
    pub _reserved: u32,
}

/// A wall-clock duration used by [`Syscall::Nanosleep`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timespec {
    /// Whole seconds.
    pub sec: u64,
    /// Fractional nanoseconds (`0..1_000_000_000`).
    pub nsec: u64,
}

/// One capability transferred to a child by [`Syscall::ProcSpawn`].
///
/// The `handle` names a handle in the *parent*'s table; the child receives a
/// duplicate attenuated to `rights`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapTransfer {
    /// Parent handle to duplicate.
    pub handle: u64,
    /// Rights mask for the child's duplicate.
    pub rights: u64,
}

#[cfg(test)]
mod tests {
    use super::{decode_ret, Error, Syscall, ABI_VERSION};

    #[test]
    fn abi_version_is_nonzero() {
        assert_ne!(ABI_VERSION, 0);
    }

    #[test]
    fn syscall_numbers_round_trip() {
        for number in 0..=12u64 {
            let syscall = Syscall::from_u64(number).expect("known syscall");
            assert_eq!(syscall.number(), number);
        }
        assert_eq!(Syscall::from_u64(13), None);
        assert_eq!(Syscall::from_u64(u64::MAX), None);
    }

    #[test]
    fn errors_encode_as_negative_errno() {
        assert_eq!(Error::Enosys.errno(), 38);
        assert_eq!(Error::Enosys.to_ret(), -38);
        assert_eq!(Error::Efault.to_ret(), -14);
        assert_eq!(Error::from_errno(38), Some(Error::Enosys));
        assert_eq!(Error::from_errno(0), None);
    }

    #[test]
    fn decode_ret_splits_success_and_error() {
        assert_eq!(decode_ret(0), Ok(0));
        assert_eq!(decode_ret(7), Ok(7));
        assert_eq!(decode_ret(-38), Err(Error::Enosys));
        assert_eq!(decode_ret(-14), Err(Error::Efault));
    }

    #[test]
    fn timespec_is_sixteen_bytes() {
        assert_eq!(core::mem::size_of::<super::Timespec>(), 16);
    }

    #[test]
    fn input_event_has_a_stable_layout() {
        assert_eq!(core::mem::size_of::<super::InputEvent>(), 24);
        let event = super::InputEvent {
            kind: super::INPUT_EVENT_KEY,
            code: 4,
            flags: super::INPUT_FLAG_PRESSED,
            ..Default::default()
        };
        assert_eq!(event.kind, 1);
        assert_ne!(event.flags, 0);
    }
}
