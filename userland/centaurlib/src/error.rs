//! Userland error type and result alias.

use core::fmt;

/// A userland error, stored as a positive errno.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error(i64);

/// Result alias used throughout the runtime and by programs.
pub type Result<T> = core::result::Result<T, Error>;

impl Error {
    /// A synthetic error for an unexpected value.
    pub const EIO: Self = Self(5);
    /// Operation not permitted.
    pub const EPERM: Self = Self(1);
    /// No such entry.
    pub const ENOENT: Self = Self(2);
    /// Bad file descriptor or handle.
    pub const EBADF: Self = Self(9);
    /// The operation would block.
    pub const EAGAIN: Self = Self(11);
    /// Invalid argument.
    pub const EINVAL: Self = Self(22);
    /// Result does not fit the buffer.
    pub const ERANGE: Self = Self(34);
    /// Not implemented.
    pub const ENOSYS: Self = Self(38);
    /// End of stream (reported by a closed channel peer).
    pub const EPIPE: Self = Self(32);
    /// The stream mode does not match the requested operation.
    pub const EPROTO: Self = Self(71);
    /// A capability, scope, or policy rule denied the operation.
    pub const ECAPDENIED: Self = Self(1000);

    /// Build an error from a negative syscall return value.
    ///
    /// The value must be negative; non-negative values are a programming error
    /// and are clamped to [`Error::EIO`].
    pub const fn from_ret(value: i64) -> Self {
        if value < 0 {
            Self(-value)
        } else {
            Self::EIO
        }
    }

    /// The positive errno.
    pub const fn code(self) -> i64 {
        self.0
    }

    /// A short English description.
    pub const fn message(self) -> &'static str {
        match self.0 {
            1 => "operation not permitted",
            2 => "no such file or directory",
            5 => "input/output error",
            9 => "bad file descriptor",
            11 => "resource temporarily unavailable",
            12 => "out of memory",
            13 => "permission denied",
            14 => "bad address",
            20 => "not a directory",
            21 => "is a directory",
            22 => "invalid argument",
            28 => "no space left on device",
            32 => "broken pipe",
            34 => "result too large",
            71 => "protocol error",
            1000 => "permission denied by policy",
            38 => "not implemented",
            110 => "timed out",
            _ => "unknown error",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} (errno {})", self.message(), self.0)
    }
}

/// Convert a syscall return value into a [`Result`].
pub fn check(value: i64) -> Result<i64> {
    if value < 0 {
        Err(Error::from_ret(value))
    } else {
        Ok(value)
    }
}

/// Convert a syscall return value that must be non-negative into `usize`.
pub fn check_usize(value: i64) -> Result<usize> {
    check(value).map(|value| value as usize)
}
