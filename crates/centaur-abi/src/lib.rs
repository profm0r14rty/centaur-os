#![deny(missing_docs)]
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

#[cfg(test)]
#[path = "../../test-config.rs"]
mod test_config;

/// The ABI version, bumped whenever the kernel/user boundary changes.
pub const ABI_VERSION: u32 = 17;

/// Fixed-width tag embedded in every binary compiled against this ABI.
///
/// The build check (`cargo xtask abi-check`) verifies that the kernel and the
/// userland ELF both contain this exact byte sequence, so a stale userland
/// binary cannot be booted against a newer kernel.
pub const ABI_TAG_LEN: usize = 16;

const fn abi_tag() -> [u8; ABI_TAG_LEN] {
    let prefix = b"centaur-abi-v";
    let mut out = [0u8; ABI_TAG_LEN];
    let mut index = 0;
    while index < prefix.len() {
        out[index] = prefix[index];
        index += 1;
    }
    let mut digits = [0u8; 3];
    let mut value = ABI_VERSION;
    let mut count = 0;
    if value == 0 {
        digits[0] = b'0';
        count = 1;
    }
    while value > 0 && count < 3 {
        digits[2 - count] = b'0' + (value % 10) as u8;
        value /= 10;
        count += 1;
    }
    let mut digit = 0;
    while digit < count {
        out[prefix.len() + digit] = digits[3 - count + digit];
        digit += 1;
    }
    out
}

/// The ABI tag, placed in a kept output section by both linker scripts.
#[used]
#[link_section = ".centaur_abi"]
pub static CENTAUR_ABI_TAG: [u8; ABI_TAG_LEN] = abi_tag();

/// Human-readable kernel and ABI version returned by [`INFO_VERSION`].
pub const VERSION_STRING: &str = "CentaurOS 0.1.0 (Chiron) x86_64";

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
    /// Open a path relative to a directory capability.
    OpenAt = 13,
    /// Read from a file capability.
    Read = 14,
    /// Write to a file capability.
    Write = 15,
    /// Seek a file capability.
    Seek = 16,
    /// Query metadata through a file capability.
    Stat = 17,
    /// Read one directory entry through a file capability.
    Readdir = 18,
    /// Create a CentaurFS snapshot.
    SnapshotCreate = 19,
    /// List CentaurFS snapshots.
    SnapshotList = 20,
    /// Roll CentaurFS back to a snapshot.
    SnapshotRollback = 21,
    /// Delete a CentaurFS snapshot.
    SnapshotDelete = 22,
    /// Create a bidirectional channel and write both endpoint handles.
    ChannelCreate = 23,
    /// Send a message (payload plus up to eight handles) on a channel end.
    ChannelSend = 24,
    /// Receive a message from a channel end.
    ChannelRecv = 25,
    /// Create a manual-reset signal/event object.
    SignalCreate = 26,
    /// Set a signal and wake every waiter.
    SignalSet = 27,
    /// Clear a signal.
    SignalClear = 28,
    /// Wait until a signal is set or the timeout expires.
    SignalWait = 29,
    /// Futex-style wait on a user address with an expected value.
    WaitOn = 30,
    /// Futex-style wake of up to `n` waiters on a user address.
    Wake = 31,
    /// Create a virtual memory object of the requested byte size.
    VmoCreate = 32,
    /// Map a VMO range into the calling process.
    VmoMap = 33,
    /// Unmap a VMO range from the calling process.
    VmoUnmap = 34,
    /// Copy bytes out of a VMO.
    VmoRead = 35,
    /// Copy bytes into a VMO.
    VmoWrite = 36,
    /// Create a submission/completion ring and map it into the caller.
    RingSetup = 37,
    /// Submit SQEs and optionally wait for completions.
    RingEnter = 38,
    /// Register pinned user buffers with a ring.
    RingRegister = 39,
    /// A no-op used as the synchronous syscall benchmark baseline.
    Nop = 40,
    /// Wait until one of several objects is ready.
    WaitMany = 41,
    /// Flush dirty filesystem state to stable storage.
    Sync = 42,
    /// Power the machine off (PID 1 only).
    Shutdown = 43,
    /// Reset the machine (PID 1 only).
    Reboot = 44,
    /// Query kernel information (time, memory, processes, version).
    Info = 45,
    /// Create a directory relative to a directory capability.
    Mkdir = 46,
    /// Remove a file or empty directory relative to a directory capability.
    Unlink = 47,
    /// Terminate only the calling thread.
    ThreadExit = 48,
    /// Acquire a `Net` capability (PID 1 only).
    NetAcquire = 49,
    /// Create a TCP socket from a `Net` capability.
    SocketCreate = 50,
    /// Connect a socket to a remote IPv4 endpoint.
    SocketConnect = 51,
    /// Bind a socket to a local port.
    SocketBind = 52,
    /// Put a socket into the listening state.
    SocketListen = 53,
    /// Accept one connection and return a new socket capability.
    SocketAccept = 54,
    /// Send bytes on a connected socket.
    SocketSend = 55,
    /// Receive bytes from a connected socket.
    SocketRecv = 56,
    /// Close a socket gracefully.
    SocketClose = 57,
    /// Copy interface information out of a `Net` capability.
    NetInfo = 58,
    /// Send an ICMP echo and return the round-trip time in microseconds.
    NetPing = 59,
    /// Resolve a DNS name through the interface's resolver.
    NetResolve = 60,
    /// Acquire the tracing capability (PID 1 only).
    TraceAcquire = 61,
    /// Control and read Hoofprint trace buffers.
    TraceCtl = 62,
    /// Read the previous boot's crash record into a user buffer.
    CrashRead = 63,
    /// Rename an entry between two directory capabilities.
    Rename = 64,
    /// Create a hard link between two directory capabilities.
    Link = 65,
    /// Revoke a capability and every capability delegated from it.
    CapRevoke = 66,
    /// Acquire a program-spawn allowlist capability (PID 1 only).
    SpawnAcquire = 67,
    /// Create a byte-stream pipe and write both endpoint handles.
    PipeCreate = 68,
    /// Wait for ring completions without submitting new work.
    RingWait = 69,
    /// Acquire a submission-queue poll grant (PID 1 only).
    RingPollAcquire = 70,
}

impl Syscall {
    /// Total number of syscalls in this ABI revision (numbers 0..COUNT-1).
    pub const COUNT: u64 = 71;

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
            13 => Some(Self::OpenAt),
            14 => Some(Self::Read),
            15 => Some(Self::Write),
            16 => Some(Self::Seek),
            17 => Some(Self::Stat),
            18 => Some(Self::Readdir),
            19 => Some(Self::SnapshotCreate),
            20 => Some(Self::SnapshotList),
            21 => Some(Self::SnapshotRollback),
            22 => Some(Self::SnapshotDelete),
            23 => Some(Self::ChannelCreate),
            24 => Some(Self::ChannelSend),
            25 => Some(Self::ChannelRecv),
            26 => Some(Self::SignalCreate),
            27 => Some(Self::SignalSet),
            28 => Some(Self::SignalClear),
            29 => Some(Self::SignalWait),
            30 => Some(Self::WaitOn),
            31 => Some(Self::Wake),
            32 => Some(Self::VmoCreate),
            33 => Some(Self::VmoMap),
            34 => Some(Self::VmoUnmap),
            35 => Some(Self::VmoRead),
            36 => Some(Self::VmoWrite),
            37 => Some(Self::RingSetup),
            38 => Some(Self::RingEnter),
            39 => Some(Self::RingRegister),
            40 => Some(Self::Nop),
            41 => Some(Self::WaitMany),
            42 => Some(Self::Sync),
            43 => Some(Self::Shutdown),
            44 => Some(Self::Reboot),
            45 => Some(Self::Info),
            46 => Some(Self::Mkdir),
            47 => Some(Self::Unlink),
            48 => Some(Self::ThreadExit),
            49 => Some(Self::NetAcquire),
            50 => Some(Self::SocketCreate),
            51 => Some(Self::SocketConnect),
            52 => Some(Self::SocketBind),
            53 => Some(Self::SocketListen),
            54 => Some(Self::SocketAccept),
            55 => Some(Self::SocketSend),
            56 => Some(Self::SocketRecv),
            57 => Some(Self::SocketClose),
            58 => Some(Self::NetInfo),
            59 => Some(Self::NetPing),
            60 => Some(Self::NetResolve),
            61 => Some(Self::TraceAcquire),
            62 => Some(Self::TraceCtl),
            63 => Some(Self::CrashRead),
            64 => Some(Self::Rename),
            65 => Some(Self::Link),
            66 => Some(Self::CapRevoke),
            67 => Some(Self::SpawnAcquire),
            68 => Some(Self::PipeCreate),
            69 => Some(Self::RingWait),
            70 => Some(Self::RingPollAcquire),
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
    /// Not a directory.
    Enotdir = 20,
    /// Is a directory.
    Eisdir = 21,
    /// Invalid argument.
    Einval = 22,
    /// No space left on device.
    Enospc = 28,
    /// Read-only filesystem.
    Erofs = 30,
    /// Broken pipe: the peer end of the channel is closed.
    Epipe = 32,
    /// Result too large for the buffer.
    Erange = 34,
    /// Resource deadlock avoided.
    Edeadlk = 35,
    /// File name too long.
    Enametoolong = 36,
    /// Function not implemented.
    Enosys = 38,
    /// Directory not empty.
    Enotempty = 39,
    /// Too many open files.
    Enfile = 23,
    /// Address already in use.
    Eaddrinuse = 98,
    /// Software caused a connection reset.
    Econnreset = 104,
    /// Transport endpoint is not connected.
    Enotconn = 107,
    /// Connection refused.
    Econnrefused = 111,
    /// Value too large for the data type.
    Eoverflow = 75,
    /// Operation not supported.
    Enotsup = 95,
    /// Timed out.
    Etimeout = 110,
    /// Timer expired (a linked chain's deadline).
    Etime = 62,
    /// Operation already in progress; too late to cancel.
    Ealready = 114,
    /// Operation cancelled.
    Ecanceled = 125,
    /// A capability, scope, or policy rule denied the operation.
    ///
    /// This is distinct from [`Error::Einval`]: the request was well-formed,
    /// but the caller did not hold the authority it asked to exercise.
    Ecapdenied = 1000,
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
            20 => Some(Self::Enotdir),
            21 => Some(Self::Eisdir),
            22 => Some(Self::Einval),
            28 => Some(Self::Enospc),
            30 => Some(Self::Erofs),
            32 => Some(Self::Epipe),
            34 => Some(Self::Erange),
            35 => Some(Self::Edeadlk),
            36 => Some(Self::Enametoolong),
            38 => Some(Self::Enosys),
            39 => Some(Self::Enotempty),
            23 => Some(Self::Enfile),
            98 => Some(Self::Eaddrinuse),
            104 => Some(Self::Econnreset),
            107 => Some(Self::Enotconn),
            111 => Some(Self::Econnrefused),
            75 => Some(Self::Eoverflow),
            95 => Some(Self::Enotsup),
            110 => Some(Self::Etimeout),
            62 => Some(Self::Etime),
            114 => Some(Self::Ealready),
            125 => Some(Self::Ecanceled),
            1000 => Some(Self::Ecapdenied),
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

/// Object kind reported by [`Syscall::CapInfo`]: a process.
pub const KIND_PROCESS: u32 = 0;
/// Object kind: a thread.
pub const KIND_THREAD: u32 = 1;
/// Object kind: a virtual memory object.
pub const KIND_VMO: u32 = 2;
/// Object kind: an input device.
pub const KIND_INPUT: u32 = 3;
/// Object kind: a file or directory.
pub const KIND_FILE: u32 = 4;
/// Object kind: a channel endpoint.
pub const KIND_CHANNEL: u32 = 5;
/// Object kind: a signal.
pub const KIND_SIGNAL: u32 = 6;
/// Object kind: an asynchronous ring.
pub const KIND_RING: u32 = 7;
/// Object kind: a network capability.
pub const KIND_NET: u32 = 8;
/// Object kind: a socket capability.
pub const KIND_SOCKET: u32 = 9;
/// Object kind: the tracing capability.
pub const KIND_TRACE: u32 = 10;
/// Object kind: a program-spawn allowlist.
pub const KIND_SPAWN: u32 = 11;
/// Object kind: one end of a byte-stream pipe.
pub const KIND_PIPE: u32 = 12;
/// Socket kind: a TCP stream.
pub const SOCKET_KIND_TCP: u32 = 0;

/// The raw handle that PID 1 receives as its bootstrap root directory.
///
/// A fresh process has an empty handle table, so the kernel inserts the init
/// root capability first: index 0, generation 0. Other processes receive their
/// root capability from their parent through [`Syscall::ProcSpawn`] and use the
/// handle value the parent passes them.
pub const BOOTSTRAP_ROOT_HANDLE: u64 = 0;

/// Open flag: the returned handle may read.
pub const OPEN_READ: u32 = 1 << 0;
/// Open flag: the returned handle may write.
pub const OPEN_WRITE: u32 = 1 << 1;
/// Open flag: create a regular file if the final component is missing.
pub const OPEN_CREATE: u32 = 1 << 2;
/// Open flag: fail unless the object is a directory.
pub const OPEN_DIRECTORY: u32 = 1 << 3;

/// Capability right: read (`centaur_cap::Rights::READ`).
pub const RIGHT_READ: u64 = 1 << 0;
/// Capability right: write (`centaur_cap::Rights::WRITE`).
pub const RIGHT_WRITE: u64 = 1 << 1;
/// Capability right: map (`centaur_cap::Rights::MAP`).
pub const RIGHT_MAP: u64 = 1 << 2;
/// Capability right: duplicate (`centaur_cap::Rights::DUP`).
pub const RIGHT_DUP: u64 = 1 << 3;
/// Capability right: transfer to a child (`centaur_cap::Rights::TRANSFER`).
pub const RIGHT_TRANSFER: u64 = 1 << 4;
/// Capability right: wait on the object (`centaur_cap::Rights::WAIT`).
pub const RIGHT_WAIT: u64 = 1 << 5;
/// Capability right: signal the object (`centaur_cap::Rights::SIGNAL`).
pub const RIGHT_SIGNAL: u64 = 1 << 6;
/// Capability right: kill the object (`centaur_cap::Rights::KILL`).
pub const RIGHT_KILL: u64 = 1 << 7;
/// Capability right: connect a socket.
pub const RIGHT_CONNECT: u64 = 1 << 8;
/// Capability right: accept a connection.
pub const RIGHT_ACCEPT: u64 = 1 << 9;
/// Capability right: send on a socket.
pub const RIGHT_SEND: u64 = 1 << 10;
/// Capability right: receive from a socket.
pub const RIGHT_RECV: u64 = 1 << 11;
/// Capability right: bind a socket to a port.
pub const RIGHT_BIND: u64 = 1 << 12;
/// Capability right: listen on a socket.
pub const RIGHT_LISTEN: u64 = 1 << 13;
/// Capability right: control and read Hoofprint traces.
pub const RIGHT_TRACE: u64 = 1 << 14;

/// Channel message flag: return `EAGAIN` instead of blocking.
pub const CHANNEL_NONBLOCK: u32 = 1;
/// Maximum payload bytes in one channel message.
pub const CHANNEL_MAX_BYTES: u64 = 4096;
/// Maximum handles transferred by one channel message.
pub const CHANNEL_MAX_HANDLES: u64 = 8;

/// VMO mapping permission: read.
pub const VMO_PROT_READ: u32 = 1 << 0;
/// VMO mapping permission: write.
pub const VMO_PROT_WRITE: u32 = 1 << 1;

/// A timeout of `u64::MAX` nanoseconds means "wait forever".
pub const IPC_INFINITE: u64 = u64::MAX;

/// Largest submission queue accepted by `ring_setup`.
pub const RING_MAX_SQ_ENTRIES: u32 = 4096;
/// Largest completion queue accepted by `ring_setup`.
pub const RING_MAX_CQ_ENTRIES: u32 = 16384;
/// `buf_index` value meaning "use the SQE's address and length".
pub const RING_BUFFER_NONE: u16 = u16::MAX;

/// Ring opcode: no-op.
pub const RING_OP_NOP: u8 = 0;
/// Ring opcode: read from a file or VMO.
pub const RING_OP_READ: u8 = 1;
/// Ring opcode: write to a file or VMO.
pub const RING_OP_WRITE: u8 = 2;
/// Ring opcode: send a channel message.
pub const RING_OP_CHANNEL_SEND: u8 = 3;
/// Ring opcode: receive a channel message.
pub const RING_OP_CHANNEL_RECV: u8 = 4;
/// Ring opcode: sleep for `offset` nanoseconds.
pub const RING_OP_TIMEOUT: u8 = 5;
/// Ring opcode: futex wait.
pub const RING_OP_FUTEX_WAIT: u8 = 6;
/// Ring opcode: wait for a signal.
pub const RING_OP_WAIT_SIGNAL: u8 = 7;
/// Ring opcode: connect a TCP socket.
pub const RING_OP_SOCKET_CONNECT: u8 = 8;
/// Ring opcode: accept a TCP connection.
pub const RING_OP_SOCKET_ACCEPT: u8 = 9;
/// Ring opcode: send on a TCP socket.
pub const RING_OP_SOCKET_SEND: u8 = 10;
/// Ring opcode: receive from a TCP socket.
pub const RING_OP_SOCKET_RECV: u8 = 11;
/// Ring opcode: cancel pending operations by `user_data`.
pub const RING_OP_CANCEL: u8 = 12;
/// Ring opcode: arm a deadline for the rest of a linked chain.
pub const RING_OP_LINK_TIMEOUT: u8 = 13;

/// SQE flag: the next SQE is a linked successor.
pub const RING_SQE_F_LINK: u8 = 1 << 0;
/// SQE flag: `handle` is an index into the registered-file table.
pub const RING_SQE_F_FIXED_FILE: u8 = 1 << 7;

/// `ring_setup` flag: run a kernel thread that owns the submission queue.
pub const RING_SETUP_SQPOLL: u32 = 1 << 0;
/// `ring_enter` flag: poke the submission-queue poll thread.
pub const RING_ENTER_WAKE: u32 = 1 << 0;
/// Header flag: a poll thread owns the submission queue.
pub const RING_HDR_SQPOLL: u32 = 1 << 0;

/// `ring_setup` output flag: linked SQEs are supported.
pub const RING_FEATURE_LINK: u32 = 1 << 0;
/// `ring_setup` output flag: `CANCEL` is supported.
pub const RING_FEATURE_CANCEL: u32 = 1 << 1;
/// `ring_setup` output flag: registered buffers are supported.
pub const RING_FEATURE_FIXED_BUFFERS: u32 = 1 << 2;
/// `ring_setup` output flag: registered files are supported.
pub const RING_FEATURE_FIXED_FILES: u32 = 1 << 3;
/// `ring_setup` output flag: a submission-queue poll thread is available.
pub const RING_FEATURE_SQPOLL: u32 = 1 << 4;
/// `ring_setup` output flag: `ring_wait` blocks on the completion queue.
pub const RING_FEATURE_WAIT: u32 = 1 << 5;

/// `ring_register` kind: pin registered buffers.
pub const RING_REGISTER_BUFFERS: u32 = 0;
/// `ring_register` kind: register fixed files.
pub const RING_REGISTER_FILES: u32 = 1;
/// `ring_register` kind: unregister every buffer.
pub const RING_REGISTER_UNREGISTER_BUFFERS: u32 = 2;
/// `ring_register` kind: unregister every fixed file.
pub const RING_REGISTER_UNREGISTER_FILES: u32 = 3;

/// Largest number of concurrently pending operations one ring may own.
pub const RING_MAX_PENDING: u32 = 16_384;
/// Default pending-operation capacity when `ring_setup` passes zero.
pub const RING_DEFAULT_PENDING: u32 = 256;
/// Largest number of fixed files one ring may register.
pub const RING_MAX_FIXED_FILES: u32 = 256;

/// The setup record written by `ring_setup`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RingSetup {
    /// Ring capability handle.
    pub handle: u64,
    /// User virtual base of the mapping.
    pub base: u64,
    /// Submission queue entries (power of two).
    pub sq_entries: u32,
    /// Completion queue entries (power of two).
    pub cq_entries: u32,
    /// Byte offset of the submission queue from `base`.
    pub sq_offset: u32,
    /// Byte offset of the completion queue from `base`.
    pub cq_offset: u32,
    /// Byte offset of the header from `base` (zero today).
    pub header_offset: u32,
    /// Reserved flags (zero today).
    pub flags: u32,
}

/// One registered buffer descriptor for `ring_register`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RingBuffer {
    /// Page-aligned user address.
    pub addr: u64,
    /// Length in bytes (page-aligned).
    pub len: u64,
}

/// Maximum handles accepted by `wait_many`.
pub const WAIT_MANY_MAX: usize = 16;

/// Seek origin: the start of the file.
pub const SEEK_SET: u32 = 0;
/// Seek origin: the current file offset.
pub const SEEK_CUR: u32 = 1;
/// Seek origin: the end of the file.
pub const SEEK_END: u32 = 2;

/// File kind: a regular file.
pub const FILE_KIND_FILE: u32 = 0;
/// File kind: a directory.
pub const FILE_KIND_DIRECTORY: u32 = 1;

/// Metadata returned by [`Syscall::Stat`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileStat {
    /// Stable inode number within the filesystem.
    pub ino: u64,
    /// File size in bytes (zero for directories).
    pub size: u64,
    /// [`FILE_KIND_FILE`] or [`FILE_KIND_DIRECTORY`].
    pub kind: u32,
    /// Unix-style mode bits, including the file type.
    pub mode: u32,
}

/// Header copied before a directory-entry name by [`Syscall::Readdir`].
///
/// The syscall writes this header followed immediately by `name_len` bytes of
/// UTF-8 name and returns the next cursor. A zero return means end-of-directory.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirEntryHeader {
    /// Inode number of the entry.
    pub ino: u64,
    /// [`FILE_KIND_FILE`] or [`FILE_KIND_DIRECTORY`].
    pub kind: u32,
    /// Number of name bytes that follow the header.
    pub name_len: u32,
}

/// One handle moved by [`Syscall::ChannelSend`].
///
/// `handle` names a handle in the sender's table. The kernel requires the
/// `TRANSFER` right, removes the handle from the sender, and gives the receiver
/// a handle attenuated to `rights`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChannelHandle {
    /// Handle in the sender's table.
    pub handle: u64,
    /// Rights mask for the receiver's handle.
    pub rights: u64,
}

/// The spawn record consumed by [`Syscall::ProcSpawn`].
///
/// `args` and `env` point at `len` bytes each of NUL-separated strings. The
/// kernel copies everything, splits the strings, and lays out `argv`/`envp` on
/// the child's initial stack. When `out_handle` is non-zero the kernel writes a
/// process-capability handle (with `WAIT|KILL` rights) for the child there.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpawnInfo {
    /// Address of a `[CapTransfer]` array.
    pub caps: u64,
    /// Number of capability transfers.
    pub caps_len: u64,
    /// Address of the NUL-separated argument bytes.
    pub args: u64,
    /// Number of argument bytes.
    pub args_len: u64,
    /// Address of the NUL-separated environment bytes.
    pub env: u64,
    /// Number of environment bytes.
    pub env_len: u64,
    /// Address where the kernel writes the child process handle, or zero.
    pub out_handle: u64,
    /// Optional `Spawn` capability handle. Required for every non-PID-1
    /// caller; the kernel checks the program below against its allowlist.
    pub spawn_cap: u64,
    /// Address of the requested program path, or zero to use `args[0]`.
    pub program: u64,
    /// Length of the requested program path.
    pub program_len: u64,
}

/// Largest argument or environment byte string accepted by `ProcSpawn`.
pub const SPAWN_MAX_BYTES: u64 = 64 * 1024;

/// `Info` query: nanoseconds since boot, written as one little-endian `u64`.
pub const INFO_UPTIME_NS: u64 = 0;
/// `Info` query: CMOS wall clock, written as one [`WallClock`].
pub const INFO_WALLCLOCK: u64 = 1;
/// `Info` query: physical memory summary, written as one [`MemoryInfo`].
pub const INFO_MEMORY: u64 = 2;
/// `Info` query: one process by index, written as [`ProcessInfo`] + name bytes.
pub const INFO_PROCESS: u64 = 3;
/// `Info` query: kernel version string.
pub const INFO_VERSION: u64 = 4;
/// `Info` query: number of live processes, returned as the syscall result.
pub const INFO_PROCESS_COUNT: u64 = 5;
/// `Info` query: human-readable hardware report (UTF-8 text).
pub const INFO_HWINFO: u64 = 6;
/// `Info` query: tell the kernel that PID 1 reached the shell or login.
///
/// The kernel fades the boot splash out and hands the framebuffer to the text
/// console. Returns zero; a second call is a no-op.
pub const INFO_SPLASH_DONE: u64 = 7;
/// `Info` query: copy the kernel log ring out as UTF-8 with ANSI SGR codes.
///
/// The ring holds the most recent records even while the splash owns the
/// framebuffer. A buffer shorter than the ring returns `ERANGE`.
pub const INFO_LOG_RING: u64 = 8;
/// `Info` query: select console sinks. The argument is a bit mask: bit 0 is
/// the serial port and bit 1 is the framebuffer. Only PID 1 may call it; an
/// empty mask returns `EINVAL` and another process returns `EPERM`.
pub const INFO_CONSOLE_SET: u64 = 9;
/// `Info` query: ABI version, written as one little-endian `u32`.
///
/// Userland checks this before calling any other syscall so a kernel/userland
/// mismatch exits with a clear message instead of misinterpreting a number.
pub const INFO_ABI_VERSION: u64 = 10;
/// `Info` test hook: register a user address whose `#PF` exits only the
/// faulting thread. Compiled only into `qtest-r4` kernels; every other kernel
/// returns `EINVAL`.
pub const INFO_TLB_PROBE: u64 = 100;

/// Process state reported by [`INFO_PROCESS`].
pub const PROCESS_STATE_RUNNING: u32 = 0;
/// Process state reported by [`INFO_PROCESS`].
pub const PROCESS_STATE_ZOMBIE: u32 = 1;

/// A wall-clock time read from the CMOS RTC.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WallClock {
    /// Full year.
    pub year: u16,
    /// Month (`1..=12`).
    pub month: u8,
    /// Day of month (`1..=31`).
    pub day: u8,
    /// Hour (`0..=23`).
    pub hour: u8,
    /// Minute (`0..=59`).
    pub minute: u8,
    /// Second (`0..=59`).
    pub second: u8,
    /// Reserved; zero.
    pub _reserved: u8,
}

/// Network interface information returned by [`Syscall::NetInfo`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetInfo {
    /// Interface MAC address.
    pub mac: [u8; 6],
    /// IPv4 address.
    pub ip: [u8; 4],
    /// Prefix length.
    pub prefix: u8,
    /// Padding.
    pub reserved: u8,
    /// Default gateway.
    pub gateway: [u8; 4],
    /// DNS server.
    pub dns: [u8; 4],
    /// Link MTU.
    pub mtu: u16,
    /// Live ARP entries.
    pub arp_entries: u32,
    /// Live DNS cache entries.
    pub dns_entries: u32,
    /// IPv4 fragments dropped.
    pub fragments_dropped: u64,
    /// Frames received.
    pub rx_frames: u64,
    /// Frames transmitted.
    pub tx_frames: u64,
}

/// Physical memory summary returned by [`INFO_MEMORY`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryInfo {
    /// Total usable physical bytes.
    pub total_bytes: u64,
    /// Bytes currently free.
    pub free_bytes: u64,
}

/// One process row returned by [`INFO_PROCESS`].
///
/// The kernel writes this header followed by `name_len` bytes of name, and
/// returns the total bytes written.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessInfo {
    /// Process identifier.
    pub pid: u64,
    /// [`PROCESS_STATE_RUNNING`] or [`PROCESS_STATE_ZOMBIE`].
    pub state: u32,
    /// Number of name bytes that follow this header.
    pub name_len: u32,
}

/// `trace_ctl` operation: enable tracing.
pub const TRACE_OP_ON: u32 = 0;
/// `trace_ctl` operation: disable tracing.
pub const TRACE_OP_OFF: u32 = 1;
/// `trace_ctl` operation: copy every surviving record into the user buffer.
pub const TRACE_OP_DUMP: u32 = 2;
/// `trace_ctl` operation: fill a [`TraceInfo`].
pub const TRACE_OP_INFO: u32 = 3;
/// `trace_ctl` operation: fill the event-name table.
pub const TRACE_OP_NAMES: u32 = 4;
/// `trace_ctl` operation: disable tracing and discard every record.
pub const TRACE_OP_CLEAR: u32 = 5;

/// One 32-byte Hoofprint record as returned by [`Syscall::TraceCtl`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TraceEvent {
    /// Raw timestamp counter.
    pub tsc: u64,
    /// 1-based write sequence; `0` while the writer is mid-update.
    pub seq: u32,
    /// Dense CPU index.
    pub cpu: u16,
    /// Compile-time event id.
    pub id: u16,
    /// First event argument.
    pub a: u32,
    /// Second event argument.
    pub b: u32,
    /// Third event argument.
    pub c: u32,
    /// Reserved; zero.
    pub reserved: u32,
}

/// Summary returned by [`TRACE_OP_INFO`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TraceInfo {
    /// Non-zero when recording is enabled.
    pub enabled: u32,
    /// Number of CPUs with a ring.
    pub cpu_count: u32,
    /// Records retained per CPU.
    pub capacity: u32,
    /// Number of registered event names.
    pub event_count: u32,
    /// TSC frequency in hertz (zero before calibration).
    pub tsc_hz: u64,
    /// Total records ever written across all CPUs.
    pub written: u64,
}

/// One event-name entry returned by [`TRACE_OP_NAMES`].
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TraceName {
    /// Numeric event id.
    pub id: u32,
    /// Number of valid bytes in `name`.
    pub len: u32,
    /// UTF-8 name, NUL-padded to 32 bytes.
    pub name: [u8; 32],
}

impl core::fmt::Debug for TraceName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TraceName")
            .field("id", &self.id)
            .field("len", &self.len)
            .field(
                "name",
                &core::str::from_utf8(&self.name[..self.len as usize]).unwrap_or("<invalid>"),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_ret, Error, Syscall, ABI_TAG_LEN, ABI_VERSION, CENTAUR_ABI_TAG};

    #[test]
    fn abi_version_is_nonzero() {
        assert_ne!(ABI_VERSION, 0);
    }

    #[test]
    fn abi_version_fits_the_tag() {
        const { assert!(ABI_VERSION <= 999) };
    }

    #[test]
    fn abi_tag_encodes_the_version() {
        assert_eq!(ABI_TAG_LEN, 16);
        assert_eq!(&CENTAUR_ABI_TAG[..13], b"centaur-abi-v");
        let mut digits = [0u8; 3];
        let mut value = ABI_VERSION;
        let mut count = 0;
        if value == 0 {
            digits[0] = b'0';
            count = 1;
        }
        while value > 0 && count < 3 {
            digits[2 - count] = b'0' + (value % 10) as u8;
            value /= 10;
            count += 1;
        }
        for index in 0..count {
            assert_eq!(
                CENTAUR_ABI_TAG[13 + index],
                digits[3 - count + index],
                "ABI tag digit {index} does not match ABI_VERSION"
            );
        }
    }

    #[test]
    fn capability_denial_has_its_own_errno() {
        assert_eq!(Error::Ecapdenied.errno(), 1000);
        assert_ne!(Error::Ecapdenied, Error::Einval);
        assert_eq!(Error::from_errno(1000), Some(Error::Ecapdenied));
    }

    #[test]
    fn syscall_numbers_round_trip() {
        for number in 0..Syscall::COUNT {
            let syscall = Syscall::from_u64(number).expect("known syscall");
            assert_eq!(syscall.number(), number);
        }
        assert_eq!(Syscall::from_u64(42), Some(Syscall::Sync));
        assert_eq!(Syscall::from_u64(45), Some(Syscall::Info));
        assert_eq!(Syscall::from_u64(49), Some(Syscall::NetAcquire));
        assert_eq!(Syscall::from_u64(60), Some(Syscall::NetResolve));
        assert_eq!(Syscall::from_u64(62), Some(Syscall::TraceCtl));
        assert_eq!(Syscall::from_u64(63), Some(Syscall::CrashRead));
        assert_eq!(Syscall::from_u64(64), Some(Syscall::Rename));
        assert_eq!(Syscall::from_u64(65), Some(Syscall::Link));
        assert_eq!(Syscall::from_u64(66), Some(Syscall::CapRevoke));
        assert_eq!(Syscall::from_u64(67), Some(Syscall::SpawnAcquire));
        assert_eq!(Syscall::from_u64(68), Some(Syscall::PipeCreate));
        assert_eq!(Syscall::from_u64(69), Some(Syscall::RingWait));
        assert_eq!(Syscall::from_u64(70), Some(Syscall::RingPollAcquire));
        assert_eq!(Syscall::from_u64(71), None);
        assert_eq!(Syscall::from_u64(u64::MAX), None);
    }

    #[test]
    fn errors_encode_as_negative_errno() {
        assert_eq!(Error::Enosys.errno(), 38);
        assert_eq!(Error::Enosys.to_ret(), -38);
        assert_eq!(Error::Efault.to_ret(), -14);
        assert_eq!(Error::Enotdir.to_ret(), -20);
        assert_eq!(Error::Enametoolong.to_ret(), -36);
        assert_eq!(Error::Enotempty.to_ret(), -39);
        assert_eq!(Error::Epipe.to_ret(), -32);
        assert_eq!(Error::Etimeout.to_ret(), -110);
        assert_eq!(Error::from_errno(38), Some(Error::Enosys));
        assert_eq!(Error::from_errno(20), Some(Error::Enotdir));
        assert_eq!(Error::from_errno(32), Some(Error::Epipe));
        assert_eq!(Error::from_errno(110), Some(Error::Etimeout));
        assert_eq!(Error::from_errno(0), None);
    }

    #[test]
    fn filesystem_structs_have_stable_layouts() {
        assert_eq!(core::mem::size_of::<super::FileStat>(), 24);
        assert_eq!(core::mem::size_of::<super::DirEntryHeader>(), 16);
        assert_eq!(core::mem::size_of::<super::ChannelHandle>(), 16);
        assert_eq!(core::mem::size_of::<super::RingSetup>(), 40);
        assert_eq!(core::mem::size_of::<super::RingBuffer>(), 16);
        assert_eq!(core::mem::size_of::<super::SpawnInfo>(), 80);
        assert_eq!(core::mem::size_of::<super::WallClock>(), 8);
        assert_eq!(core::mem::size_of::<super::MemoryInfo>(), 16);
        assert_eq!(core::mem::size_of::<super::ProcessInfo>(), 16);
        assert_eq!(core::mem::size_of::<super::NetInfo>(), 56);
        assert_eq!(core::mem::size_of::<super::TraceEvent>(), 32);
        assert_eq!(core::mem::size_of::<super::TraceInfo>(), 32);
        assert_eq!(core::mem::size_of::<super::TraceName>(), 40);
        assert_eq!(super::BOOTSTRAP_ROOT_HANDLE, 0);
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
