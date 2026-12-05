//! System calls: entry, dispatch, and the v0 syscall set.
//!
//! The assembly entry in `arch/syscall.s` is installed through the `LSTAR` MSR
//! and builds a [`TrapFrame`] before calling
//! [`syscall_dispatch`]. The dispatcher is a pure function of the frame, so a
//! kernel self-test can drive it directly with a synthetic frame and assert the
//! error conventions without entering ring 3.
//!
//! The v0 syscalls operate at the thread level: there is no process model until
//! `MG 5.2`, so [`Syscall::GetPid`] returns a placeholder and [`Syscall::Exit`]
//! terminates the calling thread.

use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicU64, Ordering};

use centaur_abi::{
    ChannelHandle, Error, InputEvent, RingBuffer, RingSetup, Syscall, Timespec, CHANNEL_MAX_BYTES,
    CHANNEL_MAX_HANDLES, CHANNEL_NONBLOCK, FILE_KIND_DIRECTORY, FILE_KIND_FILE, SEEK_CUR, SEEK_END,
    SEEK_SET, VMO_PROT_READ, VMO_PROT_WRITE, WAIT_MANY_MAX,
};
use centaur_cap::{Handle, Rights};
use centaur_cpu::TrapFrame;
use centaur_log::info;
use centaur_mm::paging::Permissions;
use centaur_mm::{VirtAddr, VmaKind, PAGE_SIZE};
use centaur_ring::layout::RingLayout;
use centaur_trace::events;
use centaur_vfs::{FileHandle, SeekFrom};

use crate::hoofprint::trace;
use crate::{
    cap, channel, console, cpu, fs, futex, input, mm, process, ring, sched, signal, socket, vmo,
};

/// `IA32_EFER` model-specific register.
const EFER: u32 = 0xC000_0080;
/// `EFER.SCE` — enable `SYSCALL`/`SYSRET`.
const EFER_SCE: u64 = 1 << 0;
/// `IA32_STAR` model-specific register.
const STAR: u32 = 0xC000_0081;
/// `IA32_LSTAR` model-specific register (the `SYSCALL` entry point).
const LSTAR: u32 = 0xC000_0082;
/// `IA32_SFMASK` model-specific register (RFLAGS mask applied by `SYSCALL`).
const SFMASK: u32 = 0xC000_0084;

/// `STAR` value: kernel CS `0x08` in bits 47:32 and user base `0x10` in bits
/// 63:48, so `SYSCALL` loads CS `0x08`/SS `0x10` and `SYSRET` yields CS `0x23`
/// and SS `0x1B`.
const STAR_VALUE: u64 = (0x10u64 << 48) | (0x08u64 << 32);
/// `SFMASK` value clearing `TF` (8), `IF` (9), `DF` (10), and `AC` (18).
const SFMASK_VALUE: u64 = (1 << 8) | (1 << 9) | (1 << 10) | (1 << 18);

/// Maximum bytes of user memory copied from the kernel per `debug_write` chunk.
const DEBUG_WRITE_CHUNK: usize = 256;

// The assembly `SYSCALL` entry point installed in `LSTAR`.
extern "C" {
    fn syscall_entry();
}

core::arch::global_asm!(include_str!("arch/syscall.s"));

/// Enable `SYSCALL`/`SYSRET` and program the four system-call MSRs.
///
/// Returns `true` when every programmed value reads back correctly.
pub fn init() -> bool {
    let sce = program_syscall_msrs();
    let star = cpu::rdmsr(STAR) == STAR_VALUE;
    let lstar = cpu::rdmsr(LSTAR) == syscall_entry as *const () as usize as u64;
    let sfmask = cpu::rdmsr(SFMASK) == SFMASK_VALUE;
    info!(
        target: "syscall",
        "SYSCALL/SYSRET: SCE={} STAR={:#x} LSTAR={:#x} SFMASK={:#x}",
        sce,
        cpu::rdmsr(STAR),
        cpu::rdmsr(LSTAR),
        cpu::rdmsr(SFMASK),
    );
    sce && star && lstar && sfmask
}

/// Program the per-CPU system-call MSRs on an application processor.
///
/// `EFER.SCE`, `STAR`, `LSTAR`, and `SFMASK` are per logical processor. A user
/// thread may be scheduled on any CPU, so every AP must enter ring 3 through
/// the same `syscall` gate as the BSP.
pub fn init_ap() -> bool {
    let ok = program_syscall_msrs();
    info!(
        target: "syscall",
        "cpu {} SYSCALL MSRs: SCE={} LSTAR={:#x}",
        crate::percpu::cpu_id(),
        ok,
        cpu::rdmsr(LSTAR),
    );
    ok
}

/// Re-program the per-CPU system-call MSRs if they do not hold the expected
/// values. Called before entering a user thread so a CPU that missed bring-up
/// (or whose MSRs were reset) can never execute a `SYSCALL` into address zero.
pub fn ensure_msrs() {
    let expected = syscall_entry as *const () as usize as u64;
    if cpu::rdmsr(LSTAR) != expected
        || cpu::rdmsr(STAR) != STAR_VALUE
        || cpu::rdmsr(SFMASK) != SFMASK_VALUE
        || cpu::rdmsr(EFER) & EFER_SCE == 0
    {
        let _ = program_syscall_msrs();
    }
}

/// Program the system-call MSRs and return whether `EFER.SCE` is set.
fn program_syscall_msrs() -> bool {
    let efer = cpu::rdmsr(EFER);
    cpu::wrmsr(EFER, efer | EFER_SCE);
    cpu::wrmsr(STAR, STAR_VALUE);
    cpu::wrmsr(LSTAR, syscall_entry as *const () as usize as u64);
    cpu::wrmsr(SFMASK, SFMASK_VALUE);
    cpu::rdmsr(EFER) & EFER_SCE != 0
}

/// The Rust side of the assembly entry.
///
/// Reads the syscall number and arguments from `frame`, dispatches, and stores
/// the result in `frame.rax` (the signed `i64` convention from `centaur-abi`).
#[no_mangle]
pub extern "C" fn syscall_dispatch(frame: &mut TrapFrame) {
    crate::sched::consume_previous();
    if frame.rip == 0 {
        crate::kqtest!(
            "QTEST: syscall rip0 tid={} num={}",
            crate::thread::current_id(),
            frame.rax
        );
    }
    let number = frame.rax;
    trace!(events::SYSCALL_ENTER, number, frame.rdi, frame.rsi);
    let result = match Syscall::from_u64(frame.rax) {
        Some(Syscall::DebugWrite) => debug_write(frame.rdi, frame.rsi),
        Some(Syscall::Exit) => process::exit_current(frame.rdi as i32),
        Some(Syscall::Yield) => {
            sched::yield_now();
            Ok(0)
        }
        Some(Syscall::Nanosleep) => nanosleep(frame.rdi),
        Some(Syscall::GetPid) => Ok(process::getpid()),
        Some(Syscall::CapDup) => cap::dup(cap::current_process(), frame.rdi, frame.rsi),
        Some(Syscall::CapDrop) => cap::drop_handle(cap::current_process(), frame.rdi),
        Some(Syscall::CapInfo) => cap::info(cap::current_process(), frame.rdi),
        Some(Syscall::CapRevoke) => cap::revoke(cap::current_process(), frame.rdi),
        Some(Syscall::SpawnAcquire) => {
            spawn_acquire(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::ProcSpawn) => {
            process::proc_spawn(process::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::Wait) => process::wait(process::current_process(), frame.rdi),
        Some(Syscall::Kill) => process::kill(process::current_process(), frame.rdi),
        Some(Syscall::ThreadCreate) => {
            process::thread_create(process::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::InputRead) => {
            input_read(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::OpenAt) => open_at(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
            frame.r8,
        ),
        Some(Syscall::Read) => file_read(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
        ),
        Some(Syscall::Write) => file_write(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
        ),
        Some(Syscall::Seek) => file_seek(
            cap::current_process(),
            frame.rdi,
            frame.rsi as i64,
            frame.rdx,
        ),
        Some(Syscall::Stat) => file_stat(cap::current_process(), frame.rdi, frame.rsi),
        Some(Syscall::Readdir) => readdir(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
        ),
        Some(Syscall::SnapshotCreate) => {
            snapshot_create(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::SnapshotList) => {
            snapshot_list(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::SnapshotRollback) => {
            snapshot_rollback(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::SnapshotDelete) => {
            snapshot_delete(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::ChannelCreate) => channel_create(cap::current_process(), frame.rdi),
        Some(Syscall::ChannelSend) => channel_send(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
            frame.r8,
            frame.r9,
        ),
        Some(Syscall::ChannelRecv) => channel_recv(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
            frame.r8,
            frame.r9,
        ),
        Some(Syscall::SignalCreate) => signal_create(cap::current_process()),
        Some(Syscall::SignalSet) => signal_set(cap::current_process(), frame.rdi),
        Some(Syscall::SignalClear) => signal_clear(cap::current_process(), frame.rdi),
        Some(Syscall::SignalWait) => signal_wait(cap::current_process(), frame.rdi, frame.rsi),
        Some(Syscall::WaitOn) => wait_on(cap::current_process(), frame.rdi, frame.rsi, frame.rdx),
        Some(Syscall::Wake) => wake(cap::current_process(), frame.rdi, frame.rsi),
        Some(Syscall::VmoCreate) => vmo_create(cap::current_process(), frame.rdi, frame.rsi),
        Some(Syscall::VmoMap) => vmo_map(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
            frame.r8,
        ),
        Some(Syscall::VmoUnmap) => {
            vmo_unmap(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::VmoRead) => vmo_read(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
        ),
        Some(Syscall::VmoWrite) => vmo_write(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
        ),
        Some(Syscall::RingSetup) => ring_setup(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
            frame.r8,
            frame.r9,
        ),
        Some(Syscall::RingEnter) => ring_enter(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
        ),
        Some(Syscall::RingPollAcquire) => ring_poll_acquire(cap::current_process()),
        Some(Syscall::RingWait) => ring_wait(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
        ),
        Some(Syscall::RingRegister) => ring_register(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
        ),
        Some(Syscall::Nop) => Ok(0),
        Some(Syscall::WaitMany) => wait_many_call(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
        ),
        Some(Syscall::Sync) => {
            if fs::flush() {
                Ok(0)
            } else {
                Err(Error::Eio)
            }
        }
        Some(Syscall::Shutdown) => {
            if process::getpid() != 1 {
                Err(Error::Eperm)
            } else {
                crate::power::shutdown()
            }
        }
        Some(Syscall::Reboot) => {
            if process::getpid() != 1 {
                Err(Error::Eperm)
            } else {
                crate::power::reboot()
            }
        }
        Some(Syscall::Info) => info(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        Some(Syscall::Mkdir) => mkdir(cap::current_process(), frame.rdi, frame.rsi, frame.rdx),
        Some(Syscall::Unlink) => unlink(cap::current_process(), frame.rdi, frame.rsi, frame.rdx),
        Some(Syscall::Rename) => rename(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
            frame.r8,
            frame.r9,
        ),
        Some(Syscall::Link) => link(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
            frame.r8,
            frame.r9,
        ),
        Some(Syscall::ThreadExit) => sched::exit_current(),
        Some(Syscall::NetAcquire) => net_acquire(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
        ),
        Some(Syscall::SocketCreate) => socket_create(cap::current_process(), frame.rdi, frame.rsi),
        Some(Syscall::SocketConnect) => {
            socket_connect(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::SocketBind) => socket_bind(cap::current_process(), frame.rdi, frame.rsi),
        Some(Syscall::SocketListen) => socket_listen(cap::current_process(), frame.rdi),
        Some(Syscall::SocketAccept) => socket_accept(cap::current_process(), frame.rdi),
        Some(Syscall::SocketSend) => {
            socket_send(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::SocketRecv) => {
            socket_recv(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::SocketClose) => socket_close(cap::current_process(), frame.rdi),
        Some(Syscall::NetInfo) => net_info(cap::current_process(), frame.rdi, frame.rsi, frame.rdx),
        Some(Syscall::NetPing) => net_ping(cap::current_process(), frame.rdi, frame.rsi, frame.rdx),
        Some(Syscall::NetResolve) => {
            net_resolve(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::TraceAcquire) => trace_acquire(cap::current_process()),
        Some(Syscall::TraceCtl) => trace_ctl(
            cap::current_process(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10,
        ),
        Some(Syscall::CrashRead) => {
            crash_read(cap::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::PipeCreate) => pipe_create(cap::current_process(), frame.rdi),
        None => Err(Error::Enosys),
    };
    let encoded = encode(result);
    trace!(
        events::SYSCALL_EXIT,
        number,
        encoded as u32,
        (encoded >> 32) as u32
    );
    frame.rax = encoded;
    // Every return to ring 3 checks the pending-kill flag. A thread that was
    // woken with EINTR from a blocked syscall reaches this point and exits
    // instead of running another user instruction.
    if process::kill_pending() {
        sched::exit_current();
    }
}

/// Encode a syscall result into the signed `i64` return convention.
fn encode(result: Result<u64, Error>) -> u64 {
    match result {
        Ok(value) => value,
        Err(error) => error.to_ret() as u64,
    }
}

/// `info`: copy one kernel information record into a user buffer.
fn info(kind: u64, argument: u64, buffer: u64, length: u64) -> Result<u64, Error> {
    use centaur_abi::{
        MemoryInfo, ProcessInfo, WallClock, INFO_MEMORY, INFO_PROCESS, INFO_PROCESS_COUNT,
        INFO_UPTIME_NS, INFO_VERSION, INFO_WALLCLOCK,
    };
    match kind {
        INFO_UPTIME_NS => write_value(buffer, length, &crate::time::now_ns().to_le_bytes()),
        INFO_WALLCLOCK => {
            let clock = crate::time::wall_clock().ok_or(Error::Eio)?;
            let value = WallClock {
                year: clock.year,
                month: clock.month,
                day: clock.day,
                hour: clock.hour,
                minute: clock.minute,
                second: clock.second,
                _reserved: 0,
            };
            write_value(buffer, length, as_bytes(&value))
        }
        INFO_MEMORY => {
            let stats = mm::frame::stats();
            let value = MemoryInfo {
                total_bytes: stats.usable_frames * PAGE_SIZE,
                free_bytes: stats.free_frames * PAGE_SIZE,
            };
            write_value(buffer, length, as_bytes(&value))
        }
        INFO_PROCESS => {
            let index = usize::try_from(argument).map_err(|_| Error::Einval)?;
            let (pid, state, name) = process::snapshot_entry(index).ok_or(Error::Enoent)?;
            let value = ProcessInfo {
                pid,
                state,
                name_len: name.len() as u32,
            };
            let mut bytes = as_bytes(&value).to_vec();
            bytes.extend_from_slice(name.as_bytes());
            write_value(buffer, length, &bytes)
        }
        INFO_VERSION => write_value(buffer, length, centaur_abi::VERSION_STRING.as_bytes()),
        centaur_abi::INFO_ABI_VERSION => {
            write_value(buffer, length, &centaur_abi::ABI_VERSION.to_le_bytes())
        }
        INFO_PROCESS_COUNT => Ok(process::process_count()),
        centaur_abi::INFO_HWINFO => {
            let mut text = alloc::string::String::new();
            crate::hwinfo::write_report(&mut text).map_err(|_| Error::Eio)?;
            write_value(buffer, length, text.as_bytes())
        }
        centaur_abi::INFO_SPLASH_DONE => {
            crate::splash::handoff();
            Ok(0)
        }
        centaur_abi::INFO_LOG_RING => {
            let used = crate::logring::used();
            if used as u64 > length {
                return Err(Error::Erange);
            }
            let mut text = alloc::vec![0u8; used];
            let written = crate::logring::copy_out(&mut text);
            write_value(buffer, length, &text[..written])
        }
        centaur_abi::INFO_CONSOLE_SET => {
            if process::getpid() != 1 {
                return Err(Error::Eperm);
            }
            if argument == 0 || argument & !0b11 != 0 {
                return Err(Error::Einval);
            }
            if !crate::console::set_sinks(argument & 1 != 0, argument & 2 != 0) {
                return Err(Error::Eio);
            }
            Ok(0)
        }
        #[cfg(feature = "qtest-r4")]
        centaur_abi::INFO_TLB_PROBE => {
            crate::r4test::set_probe(argument);
            Ok(0)
        }
        _ => Err(Error::Einval),
    }
}

/// Copy `bytes` into a user buffer of `length` bytes, requiring an exact fit.
fn write_value(buffer: u64, length: u64, bytes: &[u8]) -> Result<u64, Error> {
    if length < bytes.len() as u64 {
        return Err(Error::Erange);
    }
    mm::usercopy::copy_to_user(buffer, bytes).map_err(|_| Error::Efault)?;
    Ok(bytes.len() as u64)
}

/// View a `repr(C)` value as bytes.
fn as_bytes<T>(value: &T) -> &[u8] {
    // SAFETY: every caller passes a plain `repr(C)` value; reading its object
    // representation as bytes is always valid for `u8`.
    unsafe { core::slice::from_raw_parts((value as *const T).cast::<u8>(), size_of::<T>()) }
}

/// Write `length` bytes from a user buffer to the debug console.
///
/// The user buffer is read in bounded chunks so a malicious length cannot
/// overflow a kernel stack buffer. A bad pointer yields `EFAULT`, never a panic.
fn debug_write(buffer: u64, length: u64) -> Result<u64, Error> {
    let mut scratch = [0u8; DEBUG_WRITE_CHUNK];
    let mut offset = 0u64;
    while offset < length {
        let remaining = length - offset;
        let chunk = remaining.min(DEBUG_WRITE_CHUNK as u64) as usize;
        let source = buffer.checked_add(offset).ok_or(Error::Efault)?;
        mm::usercopy::copy_from_user(&mut scratch[..chunk], source).map_err(|_| Error::Efault)?;
        console::with(|console| console.write_bytes(&scratch[..chunk]));
        offset += chunk as u64;
    }
    Ok(offset)
}

/// Maximum number of input events returned by one `input_read`.
const INPUT_BATCH: usize = 32;

/// Copy up to `max_events` queued events from an `InputDevice` handle.
fn input_read(
    process: *mut process::Process,
    handle_raw: u64,
    buffer: u64,
    max_events: u64,
) -> Result<u64, Error> {
    if process.is_null() {
        return Err(Error::Eperm);
    }
    let handle = Handle::from_raw(handle_raw);
    // SAFETY: the calling thread owns the process handle table; the helper
    // clones the object before any user memory is touched.
    // SAFETY: `process` is the live process of the calling thread.
    let (object, rights) = unsafe { process::resolve_handle_locked(process, handle) }?;
    if !rights.contains(Rights::READ) {
        return Err(Error::Eperm);
    }
    let crate::kobject::KernelObject::Input(device) = object else {
        return Err(Error::Einval);
    };
    let count = usize::try_from(max_events)
        .unwrap_or(INPUT_BATCH)
        .min(INPUT_BATCH);
    if count == 0 {
        return Ok(0);
    }
    let mut events = [InputEvent::default(); INPUT_BATCH];
    let copied = input::read_events(&device, &mut events[..count]);
    if copied == 0 {
        return Ok(0);
    }
    // SAFETY: `InputEvent` is `repr(C)` with no padding (six 4-byte fields), so
    // the slice is a valid byte view of the initialised events.
    let bytes = unsafe {
        core::slice::from_raw_parts(
            events.as_ptr().cast::<u8>(),
            copied * core::mem::size_of::<InputEvent>(),
        )
    };
    mm::usercopy::copy_to_user(buffer, bytes).map_err(|_| Error::Efault)?;
    Ok(copied as u64)
}

/// Resolve a handle to a file object and the rights of the table entry.
///
/// Rights on the table entry and rights inside the [`FileHandle`] are kept in
/// sync when the handle is created; `cap_dup` can attenuate the table entry, so
/// every syscall checks the table rights before touching the object.
fn resolve_file(
    process: *mut process::Process,
    handle_raw: u64,
) -> Result<(alloc::sync::Arc<FileHandle>, Rights), Error> {
    if process.is_null() {
        return Err(Error::Eperm);
    }
    let handle = Handle::from_raw(handle_raw);
    // SAFETY: the calling thread owns the process handle table; the helper
    // clones the object before any user memory is touched.
    // SAFETY: `process` is the live process of the calling thread.
    let (object, rights) = unsafe { process::resolve_handle_locked(process, handle) }?;
    let crate::kobject::KernelObject::File(file) = object else {
        return Err(Error::Einval);
    };
    Ok((file, rights))
}

/// A handle that provides a byte stream for `read`/`write`.
enum IoObject {
    /// A file or directory handle.
    File(alloc::sync::Arc<FileHandle>),
    /// One end of a pipe.
    Pipe(alloc::sync::Arc<crate::pipe::PipeEnd>),
}

/// Resolve a handle to a byte-stream object and the rights of the table entry.
fn resolve_io(
    process: *mut process::Process,
    handle_raw: u64,
) -> Result<(IoObject, Rights), Error> {
    let (object, rights) = resolve_object(process, handle_raw)?;
    match object {
        crate::kobject::KernelObject::File(file) => Ok((IoObject::File(file), rights)),
        crate::kobject::KernelObject::Pipe(pipe) => Ok((IoObject::Pipe(pipe), rights)),
        _ => Err(Error::Einval),
    }
}

/// Maximum bytes in a path passed to `open_at`.
const PATH_MAX: usize = centaur_vfs::PATH_MAX;
/// Maximum bytes copied in one read/write syscall chunk.
const FILE_IO_CHUNK: usize = 4096;
/// Size of the metadata record written by `stat`.
const FILE_STAT_LEN: usize = 24;
/// Size of the header written by `readdir`.
const DIRENT_HEADER_LEN: usize = 16;

/// `open_at(dir, path, len, flags, rights)`: open a path below a directory
/// capability and return a new file-capability handle.
fn open_at(
    process: *mut process::Process,
    dir_raw: u64,
    path_pointer: u64,
    path_len: u64,
    flags: u64,
    rights_mask: u64,
) -> Result<u64, Error> {
    let (dir, table_rights) = resolve_file(process, dir_raw)?;
    let length = usize::try_from(path_len).map_err(|_| Error::Enametoolong)?;
    if length > PATH_MAX {
        return Err(Error::Enametoolong);
    }
    let mut bytes = alloc::vec![0u8; length];
    if length > 0 {
        mm::usercopy::copy_from_user(&mut bytes, path_pointer).map_err(|_| Error::Efault)?;
    }
    let path = core::str::from_utf8(&bytes).map_err(|_| Error::Einval)?;
    if path.as_bytes().contains(&0) {
        return Err(Error::Einval);
    }
    if !table_rights.contains(Rights::READ) {
        return Err(Error::Eperm);
    }
    let create = flags & (centaur_abi::OPEN_CREATE as u64) != 0;
    if create && !table_rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let requested = Rights::from_bits_retain(rights_mask as u32) & table_rights;
    let file = dir
        .open_at(path, flags as u32, requested, fs::mounts())
        .map_err(fs::map_error)?;
    let rights = file.rights();
    let handle = if process.is_null() {
        return Err(Error::Eperm);
    } else {
        // SAFETY: `process` is live and insert_handle serialises the table.
        unsafe {
            process::insert_handle(
                process,
                crate::kobject::KernelObject::File(alloc::sync::Arc::new(file)),
                rights,
            )?
        }
    };
    Ok(handle.to_raw())
}

/// `mkdir(dir, path, len)`: create a directory relative to a directory handle.
fn mkdir(
    process: *mut process::Process,
    dir_raw: u64,
    path_pointer: u64,
    path_len: u64,
) -> Result<u64, Error> {
    let (dir, rights) = resolve_file(process, dir_raw)?;
    if !rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let path = copy_path(path_pointer, path_len)?;
    dir.create_at(&path, centaur_vfs::FileType::Directory, 0o755, fs::mounts())
        .map_err(fs::map_error)?;
    Ok(0)
}

/// `unlink(dir, path, len)`: remove a file or empty directory.
fn unlink(
    process: *mut process::Process,
    dir_raw: u64,
    path_pointer: u64,
    path_len: u64,
) -> Result<u64, Error> {
    let (dir, rights) = resolve_file(process, dir_raw)?;
    if !rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let path = copy_path(path_pointer, path_len)?;
    dir.unlink_at(&path, fs::mounts()).map_err(fs::map_error)?;
    Ok(0)
}

/// `rename(old_dir, old_path, old_len, new_dir, new_path, new_len)`.
fn rename(
    process: *mut process::Process,
    old_dir_raw: u64,
    old_pointer: u64,
    old_len: u64,
    new_dir_raw: u64,
    new_pointer: u64,
    new_len: u64,
) -> Result<u64, Error> {
    let (old_dir, old_rights) = resolve_file(process, old_dir_raw)?;
    let (new_dir, new_rights) = resolve_file(process, new_dir_raw)?;
    if !old_rights.contains(Rights::WRITE) || !new_rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let old_path = copy_path(old_pointer, old_len)?;
    let new_path = copy_path(new_pointer, new_len)?;
    old_dir
        .rename_at(&old_path, &new_dir, &new_path, fs::mounts())
        .map_err(fs::map_error)?;
    Ok(0)
}

/// `link(old_dir, old_path, old_len, new_dir, new_path, new_len)`.
fn link(
    process: *mut process::Process,
    old_dir_raw: u64,
    old_pointer: u64,
    old_len: u64,
    new_dir_raw: u64,
    new_pointer: u64,
    new_len: u64,
) -> Result<u64, Error> {
    let (old_dir, old_rights) = resolve_file(process, old_dir_raw)?;
    let (new_dir, new_rights) = resolve_file(process, new_dir_raw)?;
    if !old_rights.contains(Rights::WRITE) || !new_rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let old_path = copy_path(old_pointer, old_len)?;
    let new_path = copy_path(new_pointer, new_len)?;
    old_dir
        .link_at(&old_path, &new_dir, &new_path, fs::mounts())
        .map_err(fs::map_error)?;
    Ok(0)
}

/// `spawn_acquire(root_dir, programs_ptr, programs_len)`: create a bounded
/// program-spawn allowlist capability for PID 1.
///
/// The list is newline-separated. An entry ending in `/` is a directory prefix;
/// every other entry must name a file that exists below `root_dir`.
fn spawn_acquire(
    process: *mut process::Process,
    root_raw: u64,
    programs_pointer: u64,
    programs_len: u64,
) -> Result<u64, Error> {
    use alloc::string::String;
    use alloc::sync::Arc;

    use crate::kobject::KernelObject;
    use crate::spawn::SpawnCap;

    if process.is_null() {
        return Err(Error::Eperm);
    }
    // SAFETY: the syscall runs on behalf of this live process.
    if unsafe { (*process).pid } != 1 {
        return Err(Error::Eperm);
    }
    let (root, rights) = resolve_file(process, root_raw)?;
    if !rights.contains(Rights::READ) {
        return Err(Error::Eperm);
    }
    let text = copy_text(programs_pointer, programs_len, centaur_abi::SPAWN_MAX_BYTES)?;
    let mut programs = Vec::new();
    for line in text.split('\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !line.ends_with('/') {
            let file = root
                .open_at(line, 0, Rights::READ, fs::mounts())
                .map_err(fs::map_error)?;
            if file.stat().map_err(fs::map_error)?.kind != centaur_vfs::FileType::File {
                return Err(Error::Einval);
            }
        }
        programs.push(String::from(line));
    }
    if programs.is_empty() {
        return Err(Error::Einval);
    }
    // SAFETY: PID 1 owns the handle table being mutated.
    let handle = unsafe {
        process::insert_handle(
            process,
            KernelObject::Spawn(Arc::new(SpawnCap::new(programs))),
            Rights::READ | Rights::DUP | Rights::TRANSFER,
        )?
    };
    Ok(handle.to_raw())
}

/// Copy a UTF-8 string of at most `max` bytes from user memory.
fn copy_text(pointer: u64, length: u64, max: u64) -> Result<alloc::string::String, Error> {
    let length = usize::try_from(length).map_err(|_| Error::Enametoolong)?;
    if length as u64 > max {
        return Err(Error::Enametoolong);
    }
    let mut bytes = alloc::vec![0u8; length];
    if length > 0 {
        mm::usercopy::copy_from_user(&mut bytes, pointer).map_err(|_| Error::Efault)?;
    }
    let text = core::str::from_utf8(&bytes).map_err(|_| Error::Einval)?;
    if text.as_bytes().contains(&0) {
        return Err(Error::Einval);
    }
    Ok(alloc::string::String::from(text))
}

/// Copy a UTF-8 path from user memory.
fn copy_path(pointer: u64, length: u64) -> Result<alloc::string::String, Error> {
    let length = usize::try_from(length).map_err(|_| Error::Enametoolong)?;
    if length > PATH_MAX {
        return Err(Error::Enametoolong);
    }
    let mut bytes = alloc::vec![0u8; length];
    if length > 0 {
        mm::usercopy::copy_from_user(&mut bytes, pointer).map_err(|_| Error::Efault)?;
    }
    let path = core::str::from_utf8(&bytes).map_err(|_| Error::Einval)?;
    if path.as_bytes().contains(&0) {
        return Err(Error::Einval);
    }
    Ok(alloc::string::String::from(path))
}

/// `read(handle, buffer, len)`: copy file bytes to user memory.
fn file_read(
    process: *mut process::Process,
    handle_raw: u64,
    buffer: u64,
    len: u64,
    flags: u64,
) -> Result<u64, Error> {
    if flags != 0 {
        return Err(Error::Einval);
    }
    let (object, rights) = resolve_io(process, handle_raw)?;
    if !rights.contains(Rights::READ) {
        return Err(Error::Eperm);
    }
    let len = usize::try_from(len).map_err(|_| Error::Einval)?;
    match object {
        IoObject::File(file) => {
            let mut remaining = len;
            let mut offset = 0u64;
            let mut scratch = [0u8; FILE_IO_CHUNK];
            let mut total = 0usize;
            while remaining > 0 {
                let chunk = remaining.min(FILE_IO_CHUNK);
                let count = file.read(&mut scratch[..chunk]).map_err(fs::map_error)?;
                if count == 0 {
                    break;
                }
                let destination = buffer.checked_add(offset).ok_or(Error::Efault)?;
                mm::usercopy::copy_to_user(destination, &scratch[..count])
                    .map_err(|_| Error::Efault)?;
                offset += count as u64;
                total += count;
                remaining -= count;
                if count < chunk {
                    break;
                }
            }
            Ok(total as u64)
        }
        IoObject::Pipe(pipe) => {
            // A pipe read returns one available chunk; the caller loops. The
            // copy runs inside the pipe's read serialisation so a fault can
            // never consume bytes.
            let want = len.min(FILE_IO_CHUNK);
            if want == 0 {
                return Ok(0);
            }
            pipe.read_into(want, |bytes| {
                mm::usercopy::copy_to_user(buffer, bytes).map_err(|_| Error::Efault)
            })
            .map(|count| count as u64)
        }
    }
}

/// `write(handle, buffer, len)`: copy user bytes into a file or pipe.
fn file_write(
    process: *mut process::Process,
    handle_raw: u64,
    buffer: u64,
    len: u64,
    flags: u64,
) -> Result<u64, Error> {
    if flags != 0 {
        return Err(Error::Einval);
    }
    let (object, rights) = resolve_io(process, handle_raw)?;
    if !rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let len = usize::try_from(len).map_err(|_| Error::Einval)?;
    match object {
        IoObject::File(file) => {
            let mut remaining = len;
            let mut offset = 0u64;
            let mut scratch = [0u8; FILE_IO_CHUNK];
            let mut total = 0usize;
            while remaining > 0 {
                let chunk = remaining.min(FILE_IO_CHUNK);
                let source = buffer.checked_add(offset).ok_or(Error::Efault)?;
                mm::usercopy::copy_from_user(&mut scratch[..chunk], source)
                    .map_err(|_| Error::Efault)?;
                let count = file.write(&scratch[..chunk]).map_err(fs::map_error)?;
                offset += count as u64;
                total += count;
                remaining -= count;
                if count < chunk {
                    break;
                }
            }
            Ok(total as u64)
        }
        IoObject::Pipe(pipe) => {
            let mut total = 0usize;
            let mut scratch = [0u8; FILE_IO_CHUNK];
            while total < len {
                let chunk = (len - total).min(FILE_IO_CHUNK);
                let source = buffer.checked_add(total as u64).ok_or(Error::Efault)?;
                if mm::usercopy::copy_from_user(&mut scratch[..chunk], source).is_err() {
                    return if total > 0 {
                        Ok(total as u64)
                    } else {
                        Err(Error::Efault)
                    };
                }
                let count = match pipe.write(&scratch[..chunk]) {
                    Ok(count) => count,
                    Err(error) => {
                        return if total > 0 {
                            Ok(total as u64)
                        } else {
                            Err(error)
                        };
                    }
                };
                total += count;
                if count < chunk {
                    break;
                }
            }
            Ok(total as u64)
        }
    }
}

/// `seek(handle, offset, whence)`: reposition a file handle.
fn file_seek(
    process: *mut process::Process,
    handle_raw: u64,
    offset: i64,
    whence: u64,
) -> Result<u64, Error> {
    let (file, _) = resolve_file(process, handle_raw)?;
    let from = match whence as u32 {
        SEEK_SET => SeekFrom::Start,
        SEEK_CUR => SeekFrom::Current,
        SEEK_END => SeekFrom::End,
        _ => return Err(Error::Einval),
    };
    file.seek(from, offset).map_err(fs::map_error)
}

/// `stat(handle, buffer)`: copy a 24-byte metadata record to user memory.
fn file_stat(process: *mut process::Process, handle_raw: u64, buffer: u64) -> Result<u64, Error> {
    let (file, rights) = resolve_file(process, handle_raw)?;
    if !rights.contains(Rights::READ) {
        return Err(Error::Eperm);
    }
    let metadata = file.stat().map_err(fs::map_error)?;
    let mut bytes = [0u8; FILE_STAT_LEN];
    bytes[0..8].copy_from_slice(&metadata.ino.to_le_bytes());
    bytes[8..16].copy_from_slice(&metadata.size.to_le_bytes());
    let kind = kind_number(metadata.kind);
    bytes[16..20].copy_from_slice(&kind.to_le_bytes());
    bytes[20..24].copy_from_slice(&metadata.mode.to_le_bytes());
    mm::usercopy::copy_to_user(buffer, &bytes).map_err(|_| Error::Efault)?;
    Ok(FILE_STAT_LEN as u64)
}

/// `readdir(handle, cursor, buffer, len)`: copy one entry header and name.
///
/// Returns the next cursor, or zero at end-of-directory.
fn readdir(
    process: *mut process::Process,
    handle_raw: u64,
    cursor: u64,
    buffer: u64,
    buffer_len: u64,
) -> Result<u64, Error> {
    let (file, rights) = resolve_file(process, handle_raw)?;
    if !rights.contains(Rights::READ) {
        return Err(Error::Eperm);
    }
    let Some(entry) = file.readdir(cursor).map_err(fs::map_error)? else {
        return Ok(0);
    };
    let name = entry.name.as_bytes();
    let needed = DIRENT_HEADER_LEN
        .checked_add(name.len())
        .ok_or(Error::Einval)?;
    let available = usize::try_from(buffer_len).map_err(|_| Error::Einval)?;
    if available < needed {
        return Err(Error::Erange);
    }
    let mut header = [0u8; DIRENT_HEADER_LEN];
    header[0..8].copy_from_slice(&entry.ino.to_le_bytes());
    let kind = kind_number(entry.kind);
    header[8..12].copy_from_slice(&kind.to_le_bytes());
    header[12..16].copy_from_slice(&(name.len() as u32).to_le_bytes());
    mm::usercopy::copy_to_user(buffer, &header).map_err(|_| Error::Efault)?;
    let name_pointer = buffer
        .checked_add(DIRENT_HEADER_LEN as u64)
        .ok_or(Error::Efault)?;
    mm::usercopy::copy_to_user(name_pointer, name).map_err(|_| Error::Efault)?;
    cursor.checked_add(1).ok_or(Error::Einval)
}

/// Copy a user string argument of bounded length.
fn user_string(pointer: u64, length: u64) -> Result<alloc::string::String, Error> {
    let length = usize::try_from(length).map_err(|_| Error::Enametoolong)?;
    if length > 255 {
        return Err(Error::Enametoolong);
    }
    let mut bytes = alloc::vec![0u8; length];
    if length > 0 {
        mm::usercopy::copy_from_user(&mut bytes, pointer).map_err(|_| Error::Efault)?;
    }
    if bytes.contains(&0) {
        return Err(Error::Einval);
    }
    core::str::from_utf8(&bytes)
        .map(alloc::string::String::from)
        .map_err(|_| Error::Einval)
}

/// Require a handle that refers to the CentaurFS root node.
fn cfs_capability(
    process: *mut process::Process,
    handle_raw: u64,
    required: Rights,
) -> Result<(), Error> {
    let (file, rights) = resolve_file(process, handle_raw)?;
    if !rights.contains(required) {
        return Err(Error::Eperm);
    }
    let node = file.node();
    if node
        .as_any()
        .and_then(|any| any.downcast_ref::<crate::fs::CfsNode>())
        .is_none()
    {
        return Err(Error::Enotsup);
    }
    Ok(())
}

/// `snapshot_create(root, name, len)`.
fn snapshot_create(
    process: *mut process::Process,
    handle_raw: u64,
    name_pointer: u64,
    name_len: u64,
) -> Result<u64, Error> {
    cfs_capability(process, handle_raw, Rights::READ | Rights::WRITE)?;
    let name = user_string(name_pointer, name_len)?;
    fs::create_snapshot(&name).map_err(fs::map_error)
}

/// `snapshot_list(root, buffer, len)` writes one name per line.
fn snapshot_list(
    process: *mut process::Process,
    handle_raw: u64,
    buffer: u64,
    buffer_len: u64,
) -> Result<u64, Error> {
    cfs_capability(process, handle_raw, Rights::READ)?;
    let snapshots = fs::list_snapshots().ok_or(Error::Enotsup)?;
    let mut bytes = alloc::vec::Vec::new();
    for snapshot in snapshots {
        bytes.extend_from_slice(snapshot.name.as_bytes());
        bytes.push(b'\n');
    }
    let available = usize::try_from(buffer_len).map_err(|_| Error::Einval)?;
    if available < bytes.len() {
        return Err(Error::Erange);
    }
    mm::usercopy::copy_to_user(buffer, &bytes).map_err(|_| Error::Efault)?;
    Ok(bytes.len() as u64)
}

/// `snapshot_rollback(root, name, len)`.
fn snapshot_rollback(
    process: *mut process::Process,
    handle_raw: u64,
    name_pointer: u64,
    name_len: u64,
) -> Result<u64, Error> {
    cfs_capability(process, handle_raw, Rights::READ | Rights::WRITE)?;
    let name = user_string(name_pointer, name_len)?;
    if fs::rollback_snapshot(&name) {
        Ok(0)
    } else {
        Err(Error::Enoent)
    }
}

/// `snapshot_delete(root, name, len)`.
fn snapshot_delete(
    process: *mut process::Process,
    handle_raw: u64,
    name_pointer: u64,
    name_len: u64,
) -> Result<u64, Error> {
    cfs_capability(process, handle_raw, Rights::READ | Rights::WRITE)?;
    let name = user_string(name_pointer, name_len)?;
    fs::delete_snapshot(&name)
        .map(|()| 0)
        .map_err(fs::map_error)
}

/// Reject a null process pointer.
fn ensure_process(process: *mut process::Process) -> Result<*mut process::Process, Error> {
    if process.is_null() {
        Err(Error::Eperm)
    } else {
        Ok(process)
    }
}

/// Resolve a handle to its kernel object and table rights.
fn resolve_object(
    process: *mut process::Process,
    handle_raw: u64,
) -> Result<(crate::kobject::KernelObject, Rights), Error> {
    let process = ensure_process(process)?;
    let handle = Handle::from_raw(handle_raw);
    // SAFETY: the calling thread owns the process handle table; the helper
    // clones the object before any user memory is touched.
    // SAFETY: `process` is the live process of the calling thread.
    unsafe { process::resolve_handle_locked(process, handle) }
}

/// Resolve a channel-end handle.
fn resolve_channel(
    process: *mut process::Process,
    handle_raw: u64,
) -> Result<(alloc::sync::Arc<channel::ChannelEnd>, Rights), Error> {
    let (object, rights) = resolve_object(process, handle_raw)?;
    match object {
        crate::kobject::KernelObject::Channel(end) => Ok((end, rights)),
        _ => Err(Error::Einval),
    }
}

/// Resolve a signal handle.
fn resolve_signal(
    process: *mut process::Process,
    handle_raw: u64,
) -> Result<(alloc::sync::Arc<signal::Signal>, Rights), Error> {
    let (object, rights) = resolve_object(process, handle_raw)?;
    match object {
        crate::kobject::KernelObject::Signal(signal) => Ok((signal, rights)),
        _ => Err(Error::Einval),
    }
}

/// Resolve a VMO handle.
fn resolve_vmo(
    process: *mut process::Process,
    handle_raw: u64,
) -> Result<(alloc::sync::Arc<vmo::Vmo>, Rights), Error> {
    let (object, rights) = resolve_object(process, handle_raw)?;
    match object {
        crate::kobject::KernelObject::Vmo(vmo) => Ok((vmo, rights)),
        _ => Err(Error::Einval),
    }
}

/// `pipe_create(out_ptr)`: create a pipe and write both endpoint handles.
///
/// The output is `[read handle u64 LE][write handle u64 LE]`. The read end
/// carries `READ|DUP|TRANSFER`; the write end carries `WRITE|DUP|TRANSFER`.
fn pipe_create(process: *mut process::Process, out_pointer: u64) -> Result<u64, Error> {
    let process = ensure_process(process)?;
    // SAFETY: `process` is the live process of the calling thread.
    let used = unsafe { process::count_handles_of_kind(process, crate::kobject::KIND_PIPE) };
    // SAFETY: as above.
    let handles = unsafe { process::handle_count(process) };
    if used + 2 > crate::limits::MAX_PIPES_PER_PROCESS
        || handles + 2 > crate::limits::MAX_HANDLES_PER_PROCESS
    {
        return Err(Error::Enomem);
    }
    // SAFETY: as above.
    let accounted = unsafe { process::accounted_pipe_bytes(process) };
    if accounted + centaur_pipe::PIPE_CAPACITY as u64 > crate::limits::MAX_PIPE_BYTES_PER_PROCESS {
        return Err(Error::Enomem);
    }

    let (read_end, write_end) = crate::pipe::Pipe::create();
    // SAFETY: `process` is live and insert_handle serialises the table.
    let read_handle = unsafe {
        process::insert_handle(
            process,
            crate::kobject::KernelObject::Pipe(read_end),
            Rights::READ | Rights::DUP | Rights::TRANSFER,
        )?
    };
    // SAFETY: as above.
    let write_handle = match unsafe {
        process::insert_handle(
            process,
            crate::kobject::KernelObject::Pipe(write_end),
            Rights::WRITE | Rights::DUP | Rights::TRANSFER,
        )
    } {
        Ok(handle) => handle,
        Err(error) => {
            // SAFETY: the read handle has not escaped to userland.
            unsafe { process::drop_handle_locked(process, read_handle) };
            return Err(error);
        }
    };

    let mut bytes = [0u8; 16];
    bytes[0..8].copy_from_slice(&read_handle.to_raw().to_le_bytes());
    bytes[8..16].copy_from_slice(&write_handle.to_raw().to_le_bytes());
    if mm::usercopy::copy_to_user(out_pointer, &bytes).is_err() {
        // SAFETY: neither handle has escaped to userland; drop both.
        unsafe {
            process::drop_handle_locked(process, read_handle);
            process::drop_handle_locked(process, write_handle);
        }
        return Err(Error::Efault);
    }
    Ok(0)
}

/// `channel_create(out_ptr)`: create a channel and write both endpoint handles.
fn channel_create(process: *mut process::Process, out_pointer: u64) -> Result<u64, Error> {
    let process = ensure_process(process)?;
    // SAFETY: `process` is live.
    // SAFETY: `process` is the live process of the calling thread.
    let used = unsafe { process::count_handles_of_kind(process, crate::kobject::KIND_CHANNEL) };
    if used + 2 > crate::limits::MAX_CHANNELS_PER_PROCESS
        // SAFETY: `process` is the live process of the calling thread.
        || unsafe { process::handle_count(process) } + 2 > crate::limits::MAX_HANDLES_PER_PROCESS
    {
        return Err(Error::Enomem);
    }
    let (first, second) = channel::Channel::create();
    let rights = Rights::READ | Rights::WRITE | Rights::TRANSFER | Rights::DUP | Rights::WAIT;
    // SAFETY: `process` is live and insert_handle serialises the table.
    let first_handle = unsafe {
        process::insert_handle(
            process,
            crate::kobject::KernelObject::Channel(first),
            rights,
        )?
    };
    // SAFETY: as above.
    let second_handle = unsafe {
        process::insert_handle(
            process,
            crate::kobject::KernelObject::Channel(second),
            rights,
        )?
    };
    let mut bytes = [0u8; 16];
    bytes[0..8].copy_from_slice(&first_handle.to_raw().to_le_bytes());
    bytes[8..16].copy_from_slice(&second_handle.to_raw().to_le_bytes());
    if mm::usercopy::copy_to_user(out_pointer, &bytes).is_err() {
        // SAFETY: neither handle has escaped to userland; drop both.
        unsafe {
            process::drop_handle_locked(process, first_handle);
            process::drop_handle_locked(process, second_handle);
        }
        return Err(Error::Efault);
    }
    Ok(0)
}

/// `channel_send(end, data, len, handles, count, flags)`.
fn channel_send(
    process: *mut process::Process,
    handle_raw: u64,
    data_pointer: u64,
    data_len: u64,
    handles_pointer: u64,
    handle_count: u64,
    flags: u64,
) -> Result<u64, Error> {
    if flags > u32::MAX as u64 || flags as u32 & !CHANNEL_NONBLOCK != 0 {
        return Err(Error::Einval);
    }
    let data_len = usize::try_from(data_len).map_err(|_| Error::Einval)?;
    if data_len as u64 > CHANNEL_MAX_BYTES {
        return Err(Error::Einval);
    }
    let handle_count = usize::try_from(handle_count).map_err(|_| Error::Einval)?;
    if handle_count as u64 > CHANNEL_MAX_HANDLES {
        return Err(Error::Einval);
    }
    let (end, rights) = resolve_channel(process, handle_raw)?;
    if !rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let mut data = alloc::vec![0u8; data_len];
    if data_len > 0 {
        mm::usercopy::copy_from_user(&mut data, data_pointer).map_err(|_| Error::Efault)?;
    }
    let mut descriptors = alloc::vec![ChannelHandle::default(); handle_count];
    if handle_count > 0 {
        let byte_len = handle_count
            .checked_mul(core::mem::size_of::<ChannelHandle>())
            .ok_or(Error::Einval)?;
        // SAFETY: `descriptors` is a `Vec<ChannelHandle>`; the byte slice covers
        // the whole allocation and is immediately overwritten by the copy.
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(descriptors.as_mut_ptr().cast::<u8>(), byte_len)
        };
        mm::usercopy::copy_from_user(bytes, handles_pointer).map_err(|_| Error::Efault)?;
    }
    let transfers: alloc::vec::Vec<channel::Transfer> = descriptors
        .iter()
        .map(|descriptor| channel::Transfer {
            handle: Handle::from_raw(descriptor.handle),
            rights: Rights::from_bits_retain(descriptor.rights as u32),
        })
        .collect();
    let block = flags as u32 & CHANNEL_NONBLOCK == 0;
    // SAFETY: `process` is the live process whose thread is making the syscall.
    unsafe { channel::send_from_process(process, &end, &data, &transfers, block) }?;
    Ok(0)
}

/// `channel_recv(end, buffer, len, handles, cap, flags)`.
fn channel_recv(
    process: *mut process::Process,
    handle_raw: u64,
    buffer: u64,
    buffer_len: u64,
    handles_pointer: u64,
    handle_cap: u64,
    flags: u64,
) -> Result<u64, Error> {
    if flags > u32::MAX as u64 || flags as u32 & !CHANNEL_NONBLOCK != 0 {
        return Err(Error::Einval);
    }
    let process = ensure_process(process)?;
    let max_data = usize::try_from(buffer_len).map_err(|_| Error::Einval)?;
    let handle_cap = usize::try_from(handle_cap).map_err(|_| Error::Einval)?;
    if handle_cap as u64 > CHANNEL_MAX_HANDLES {
        return Err(Error::Einval);
    }
    let (end, rights) = resolve_channel(process, handle_raw)?;
    if !rights.contains(Rights::READ) {
        return Err(Error::Eperm);
    }
    let block = flags as u32 & CHANNEL_NONBLOCK == 0;
    let Some(message) = end.recv(max_data, handle_cap, block)? else {
        return Ok(0);
    };
    let length = message.data.len();
    if length > 0 && mm::usercopy::copy_to_user(buffer, &message.data).is_err() {
        end.reinsert(message);
        return Err(Error::Efault);
    }
    let handles = &message.handles;
    let mut raw = alloc::vec::Vec::with_capacity(handles.len());
    for transferred in handles {
        // SAFETY: this thread owns the handle table and does not block here.
        // SAFETY: `process` is the live process of the calling thread.
        let handle = unsafe {
            process::insert_child_handle(
                process,
                transferred.object.clone(),
                transferred.rights,
                &transferred.token,
            )
        }?;
        raw.push(handle.to_raw());
    }
    if !raw.is_empty() {
        let mut bytes = alloc::vec![0u8; raw.len() * 8];
        for (index, handle) in raw.iter().enumerate() {
            bytes[index * 8..index * 8 + 8].copy_from_slice(&handle.to_le_bytes());
        }
        if mm::usercopy::copy_to_user(handles_pointer, &bytes).is_err() {
            // The payload copy already consumed the message; drop the handles
            // we inserted so the failed receive does not leak authority.
            for handle in raw {
                // SAFETY: the handles were inserted above in this table.
                unsafe {
                    process::drop_handle_locked(process, Handle::from_raw(handle));
                }
            }
            return Err(Error::Efault);
        }
    }
    Ok(length as u64)
}

/// `signal_create()`.
fn signal_create(process: *mut process::Process) -> Result<u64, Error> {
    let process = ensure_process(process)?;
    let object = crate::kobject::KernelObject::Signal(alloc::sync::Arc::new(signal::Signal::new()));
    let rights = Rights::READ
        | Rights::WRITE
        | Rights::WAIT
        | Rights::SIGNAL
        | Rights::DUP
        | Rights::TRANSFER;
    // SAFETY: this thread owns the handle table and insert_handle serialises it.
    // SAFETY: `process` is the live process of the calling thread.
    let handle = unsafe { process::insert_handle(process, object, rights)? };
    Ok(handle.to_raw())
}

/// `signal_set(handle)`.
fn signal_set(process: *mut process::Process, handle_raw: u64) -> Result<u64, Error> {
    let (signal, rights) = resolve_signal(process, handle_raw)?;
    if !rights.contains(Rights::SIGNAL) {
        return Err(Error::Eperm);
    }
    signal.set();
    Ok(0)
}

/// `signal_clear(handle)`.
fn signal_clear(process: *mut process::Process, handle_raw: u64) -> Result<u64, Error> {
    let (signal, rights) = resolve_signal(process, handle_raw)?;
    if !rights.contains(Rights::SIGNAL) {
        return Err(Error::Eperm);
    }
    signal.clear();
    Ok(0)
}

/// `signal_wait(handle, timeout_ns)`.
fn signal_wait(
    process: *mut process::Process,
    handle_raw: u64,
    timeout_ns: u64,
) -> Result<u64, Error> {
    let (signal, rights) = resolve_signal(process, handle_raw)?;
    if !rights.contains(Rights::WAIT) {
        return Err(Error::Eperm);
    }
    signal.wait(timeout_ns)?;
    Ok(0)
}

/// `wait_on(address, expected, timeout_ns)`.
fn wait_on(
    process: *mut process::Process,
    address: u64,
    expected: u64,
    timeout_ns: u64,
) -> Result<u64, Error> {
    if expected > u32::MAX as u64 {
        return Err(Error::Einval);
    }
    futex::wait_on(process, address, expected as u32, timeout_ns)
}

/// `wake(address, n)`.
fn wake(process: *mut process::Process, address: u64, n: u64) -> Result<u64, Error> {
    if n > u32::MAX as u64 {
        return Err(Error::Einval);
    }
    futex::wake(process, address, n as u32)
}

/// `vmo_create(size, flags)`.
fn vmo_create(process: *mut process::Process, size: u64, flags: u64) -> Result<u64, Error> {
    let process = ensure_process(process)?;
    if flags != 0 {
        return Err(Error::Einval);
    }
    if size == 0 || size > vmo::MAX_VMO_BYTES {
        return Err(Error::Einval);
    }
    // SAFETY: `process` is live.
    // SAFETY: `process` is the live process of the calling thread.
    let used = unsafe { process::accounted_vmo_bytes(process) };
    if used.saturating_add(size) > crate::limits::MAX_VMO_BYTES_PER_PROCESS
        // SAFETY: `process` is the live process of the calling thread.
        || unsafe { process::handle_count(process) } >= crate::limits::MAX_HANDLES_PER_PROCESS
    {
        return Err(Error::Enomem);
    }
    let object = vmo::Vmo::create(size).ok_or(Error::Enomem)?;
    let rights = Rights::READ | Rights::WRITE | Rights::MAP | Rights::DUP | Rights::TRANSFER;
    // SAFETY: `process` is live and insert_handle serialises the table.
    let handle = unsafe {
        process::insert_handle(
            process,
            crate::kobject::KernelObject::Vmo(alloc::sync::Arc::new(object)),
            rights,
        )?
    };
    Ok(handle.to_raw())
}

/// Decode a VMO protection mask into page permissions.
fn vmo_permissions(prot: u64) -> Result<Permissions, Error> {
    let prot = prot as u32;
    if prot & !(VMO_PROT_READ | VMO_PROT_WRITE) != 0 || prot == 0 {
        return Err(Error::Einval);
    }
    Ok(if prot & VMO_PROT_WRITE != 0 {
        Permissions::user_read_write()
    } else {
        Permissions::user_read()
    })
}

/// `vmo_map(handle, address, offset, length, prot)`.
fn vmo_map(
    process: *mut process::Process,
    handle_raw: u64,
    address: u64,
    offset: u64,
    length: u64,
    prot: u64,
) -> Result<u64, Error> {
    let (object, rights) = resolve_vmo(process, handle_raw)?;
    if !rights.contains(Rights::MAP) {
        return Err(Error::Eperm);
    }
    if prot > u32::MAX as u64 {
        return Err(Error::Einval);
    }
    let permissions = vmo_permissions(prot)?;
    let requested = prot as u32;
    if requested & VMO_PROT_READ != 0 && !rights.contains(Rights::READ) {
        return Err(Error::Eperm);
    }
    if requested & VMO_PROT_WRITE != 0 && !rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    if address == 0
        || !address.is_multiple_of(PAGE_SIZE)
        || !offset.is_multiple_of(PAGE_SIZE)
        || !length.is_multiple_of(PAGE_SIZE)
        || length == 0
    {
        return Err(Error::Einval);
    }
    // Checked before the physical base is used.
    if offset
        .checked_add(length)
        .is_none_or(|end| end > object.size())
    {
        return Err(Error::Einval);
    }
    let base = object.physical_base().ok_or(Error::Enotsup)?;
    let physical = base.checked_add(offset).ok_or(Error::Einval)?;
    let Some(virtual_address) = VirtAddr::try_new(address) else {
        return Err(Error::Efault);
    };
    // SAFETY: `process` is the live process whose thread is calling; it owns
    // its address space and no other thread mutates it concurrently. The pin
    // keeps the VMO alive even if the caller drops the capability handle while
    // the mapping still exists.
    let mapped = unsafe {
        (*process)
            .address_space
            .map_vmo(virtual_address, physical, length, permissions, object)
    }
    .is_ok();
    if mapped {
        Ok(0)
    } else {
        Err(Error::Einval)
    }
}

/// `vmo_unmap(handle, address, length)`.
fn vmo_unmap(
    process: *mut process::Process,
    handle_raw: u64,
    address: u64,
    length: u64,
) -> Result<u64, Error> {
    let (object, rights) = resolve_vmo(process, handle_raw)?;
    if !rights.contains(Rights::MAP) {
        return Err(Error::Eperm);
    }
    if !address.is_multiple_of(PAGE_SIZE) || !length.is_multiple_of(PAGE_SIZE) || length == 0 {
        return Err(Error::Einval);
    }
    let base = object.physical_base().ok_or(Error::Enotsup)?;
    let end = base.get().checked_add(object.size()).ok_or(Error::Einval)?;
    let Some(virtual_address) = VirtAddr::try_new(address) else {
        return Err(Error::Efault);
    };
    // SAFETY: `process` is live and owns the address space being changed.
    let unmapped = unsafe {
        let space = &(*process).address_space;
        // Only unmap pages that this VMO actually backs; a VMO handle must not
        // become authority over unrelated anonymous memory.
        for page in 0..length / PAGE_SIZE {
            let Some(page_address) = address.checked_add(page * PAGE_SIZE) else {
                return Err(Error::Eperm);
            };
            let Some(vma) = space.vma_at(page_address) else {
                return Err(Error::Eperm);
            };
            let Some(physical) = vma.physical_at(page_address) else {
                return Err(Error::Eperm);
            };
            if physical.get() < base.get() || physical.get() >= end {
                return Err(Error::Eperm);
            }
            if !matches!(vma.kind, VmaKind::Physical(_)) {
                return Err(Error::Eperm);
            }
        }
        space.unmap(virtual_address, length).is_ok()
    };
    if unmapped {
        Ok(0)
    } else {
        Err(Error::Eperm)
    }
}

/// Maximum bytes copied per VMO read/write chunk.
const VMO_IO_CHUNK: usize = 4096;

/// `vmo_read(handle, offset, buffer, length)`.
fn vmo_read(
    process: *mut process::Process,
    handle_raw: u64,
    offset: u64,
    buffer: u64,
    length: u64,
) -> Result<u64, Error> {
    let (object, rights) = resolve_vmo(process, handle_raw)?;
    if !rights.contains(Rights::READ) {
        return Err(Error::Eperm);
    }
    let length = usize::try_from(length).map_err(|_| Error::Einval)?;
    let end = usize::try_from(offset)
        .ok()
        .and_then(|start| start.checked_add(length))
        .ok_or(Error::Einval)?;
    if end as u64 > object.size() {
        return Err(Error::Einval);
    }
    let mut scratch = [0u8; VMO_IO_CHUNK];
    let mut copied = 0usize;
    while copied < length {
        let chunk = (length - copied).min(VMO_IO_CHUNK);
        object
            .read_at(offset + copied as u64, &mut scratch[..chunk])
            .map_err(|_| Error::Einval)?;
        let destination = buffer.checked_add(copied as u64).ok_or(Error::Efault)?;
        mm::usercopy::copy_to_user(destination, &scratch[..chunk]).map_err(|_| Error::Efault)?;
        copied += chunk;
    }
    Ok(copied as u64)
}

/// `vmo_write(handle, offset, buffer, length)`.
fn vmo_write(
    process: *mut process::Process,
    handle_raw: u64,
    offset: u64,
    buffer: u64,
    length: u64,
) -> Result<u64, Error> {
    let (object, rights) = resolve_vmo(process, handle_raw)?;
    if !rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let length = usize::try_from(length).map_err(|_| Error::Einval)?;
    let end = usize::try_from(offset)
        .ok()
        .and_then(|start| start.checked_add(length))
        .ok_or(Error::Einval)?;
    if end as u64 > object.size() {
        return Err(Error::Einval);
    }
    let mut scratch = [0u8; VMO_IO_CHUNK];
    let mut copied = 0usize;
    while copied < length {
        let chunk = (length - copied).min(VMO_IO_CHUNK);
        let source = buffer.checked_add(copied as u64).ok_or(Error::Efault)?;
        mm::usercopy::copy_from_user(&mut scratch[..chunk], source).map_err(|_| Error::Efault)?;
        object
            .write_at(offset + copied as u64, &scratch[..chunk])
            .map_err(|_| Error::Einval)?;
        copied += chunk;
    }
    Ok(copied as u64)
}

/// Next user address tried for a ring mapping.
static NEXT_RING_ADDRESS: AtomicU64 = AtomicU64::new(0x3000_0000);

/// Reserve a page-aligned virtual range for a ring mapping.
fn allocate_ring_address(size: u64) -> Option<u64> {
    let size = size.checked_add(PAGE_SIZE - 1)? & !(PAGE_SIZE - 1);
    let mut current = NEXT_RING_ADDRESS.load(Ordering::Relaxed);
    loop {
        let end = current.checked_add(size)?;
        if end > centaur_mm::USER_SPACE_END {
            return None;
        }
        match NEXT_RING_ADDRESS.compare_exchange(current, end, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return Some(current),
            Err(actual) => current = actual,
        }
    }
}

/// `ring_poll_acquire()`: create a submission-queue poll grant for PID 1.
///
/// A poll thread is kernel work created on behalf of one process, so the right
/// is a capability: the grant is delegated like any other, one ring per grant.
fn ring_poll_acquire(process: *mut process::Process) -> Result<u64, Error> {
    use alloc::sync::Arc;

    use crate::kobject::{KernelObject, RingPollCap};

    let process = ensure_process(process)?;
    // SAFETY: the syscall runs on behalf of this live process.
    if unsafe { (*process).pid } != 1 {
        return Err(Error::Eperm);
    }
    // SAFETY: PID 1 owns the handle table and insert_handle serialises it.
    let handle = unsafe {
        process::insert_handle(
            process,
            KernelObject::RingPoll(Arc::new(RingPollCap)),
            Rights::READ | Rights::DUP | Rights::TRANSFER,
        )?
    };
    Ok(handle.to_raw())
}

/// `ring_setup(sq_entries, cq_entries, flags, out, pending_cap, poll_cap)`.
fn ring_setup(
    process: *mut process::Process,
    sq_entries: u64,
    cq_entries: u64,
    flags: u64,
    out_pointer: u64,
    pending_cap: u64,
    poll_cap: u64,
) -> Result<u64, Error> {
    let process = ensure_process(process)?;
    let flags = u32::try_from(flags).map_err(|_| Error::Einval)?;
    if flags & !centaur_abi::RING_SETUP_SQPOLL != 0 {
        return Err(Error::Einval);
    }
    // A submission-queue poll thread needs a grant, and the grant is consumed so
    // one capability authorises one ring.
    let poll_requested = flags & centaur_abi::RING_SETUP_SQPOLL != 0;
    if poll_requested {
        let (object, rights) = resolve_object(process, poll_cap)?;
        if !rights.contains(Rights::READ) {
            return Err(Error::Eperm);
        }
        if !matches!(object, crate::kobject::KernelObject::RingPoll(_)) {
            return Err(Error::Einval);
        }
        // SAFETY: the syscall runs on behalf of this live process.
        if !unsafe { process::drop_handle_locked(process, centaur_cap::Handle::from_raw(poll_cap)) }
        {
            return Err(Error::Ebadf);
        }
    } else if poll_cap != 0 {
        return Err(Error::Einval);
    }
    let pending_cap = u32::try_from(pending_cap).map_err(|_| Error::Einval)?;
    let sq_entries = u32::try_from(sq_entries).map_err(|_| Error::Einval)?;
    let cq_entries = u32::try_from(cq_entries).map_err(|_| Error::Einval)?;
    let layout = RingLayout::new(sq_entries, cq_entries).map_err(|_| Error::Einval)?;
    // SAFETY: `process` is live.
    // SAFETY: `process` is the live process of the calling thread.
    if unsafe { process::accounted_vmo_bytes(process) }.saturating_add(layout.size)
        > crate::limits::MAX_VMO_BYTES_PER_PROCESS
        // SAFETY: `process` is the live process of the calling thread.
        || unsafe { process::handle_count(process) } >= crate::limits::MAX_HANDLES_PER_PROCESS
    {
        return Err(Error::Enomem);
    }
    let object = ring::Ring::create(sq_entries, cq_entries, pending_cap)?;
    if let Some(owner) = process::clone_current_process() {
        object.set_owner(&owner);
    }

    let mut base = None;
    let mut mapped = false;
    for _ in 0..64 {
        let Some(candidate) = allocate_ring_address(layout.size) else {
            break;
        };
        let Some(address) = VirtAddr::try_new(candidate) else {
            break;
        };
        // SAFETY: `process` is live and owns its address space.
        let result = unsafe {
            (*process).address_space.map_vmo(
                address,
                object.physical_base(),
                layout.size,
                Permissions::user_read_write(),
                alloc::sync::Arc::clone(object.vmo()),
            )
        };
        if result.is_ok() {
            base = Some(candidate);
            mapped = true;
            break;
        }
    }
    if !mapped {
        return Err(Error::Enomem);
    }
    let base = base.ok_or(Error::Enomem)?;
    if poll_requested && ring::poll::spawn(&object).is_err() {
        // SAFETY: the mapping belongs to this process and the handle never
        // escaped.
        unsafe {
            if let Some(address) = VirtAddr::try_new(base) {
                let _ = (*process).address_space.unmap(address, layout.size);
            }
        }
        return Err(Error::Enomem);
    }

    let rights =
        Rights::READ | Rights::WRITE | Rights::MAP | Rights::WAIT | Rights::DUP | Rights::TRANSFER;
    // SAFETY: this thread owns the process handle table.
    let handle = unsafe {
        (*process)
            .handles
            .insert(crate::kobject::KernelObject::Ring(object), rights)
    };

    let setup = RingSetup {
        handle: handle.to_raw(),
        base,
        sq_entries: layout.sq_entries,
        cq_entries: layout.cq_entries,
        sq_offset: layout.sq_offset as u32,
        cq_offset: layout.cq_offset as u32,
        header_offset: layout.header_offset as u32,
        flags: centaur_abi::RING_FEATURE_LINK
            | centaur_abi::RING_FEATURE_CANCEL
            | centaur_abi::RING_FEATURE_FIXED_BUFFERS
            | centaur_abi::RING_FEATURE_FIXED_FILES
            | centaur_abi::RING_FEATURE_SQPOLL
            | centaur_abi::RING_FEATURE_WAIT,
    };
    let mut bytes = [0u8; 40];
    bytes[0..8].copy_from_slice(&setup.handle.to_le_bytes());
    bytes[8..16].copy_from_slice(&setup.base.to_le_bytes());
    bytes[16..20].copy_from_slice(&setup.sq_entries.to_le_bytes());
    bytes[20..24].copy_from_slice(&setup.cq_entries.to_le_bytes());
    bytes[24..28].copy_from_slice(&setup.sq_offset.to_le_bytes());
    bytes[28..32].copy_from_slice(&setup.cq_offset.to_le_bytes());
    bytes[32..36].copy_from_slice(&setup.header_offset.to_le_bytes());
    bytes[36..40].copy_from_slice(&setup.flags.to_le_bytes());
    if mm::usercopy::copy_to_user(out_pointer, &bytes).is_err() {
        // SAFETY: the handle never escaped and the mapping is owned by this
        // process; drop both.
        unsafe {
            process::drop_handle_locked(process, handle);
            if let Some(address) = VirtAddr::try_new(base) {
                let _ = (*process).address_space.unmap(address, layout.size);
            }
        }
        return Err(Error::Efault);
    }
    Ok(0)
}

/// `ring_enter(handle, to_submit, min_complete, flags)`.
fn ring_enter(
    process: *mut process::Process,
    handle_raw: u64,
    to_submit: u64,
    min_complete: u64,
    flags: u64,
) -> Result<u64, Error> {
    let (object, rights) = resolve_object(process, handle_raw)?;
    if !rights.contains(Rights::READ) || !rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let crate::kobject::KernelObject::Ring(ring) = object else {
        return Err(Error::Einval);
    };
    // The ring already holds a weak reference to its owning process: upgrading it
    // avoids a registry lock and scan on every submission.
    let owner = ring.owner().ok_or(Error::Eperm)?;
    ring.enter(owner, to_submit, min_complete, flags)
}

/// `ring_wait(handle, min_complete, timeout_ns, flags)`.
fn ring_wait(
    process: *mut process::Process,
    handle_raw: u64,
    min_complete: u64,
    timeout_ns: u64,
    flags: u64,
) -> Result<u64, Error> {
    let (object, rights) = resolve_object(process, handle_raw)?;
    if !rights.contains(Rights::READ) || !rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let crate::kobject::KernelObject::Ring(ring) = object else {
        return Err(Error::Einval);
    };
    if flags != 0 {
        return Err(Error::Einval);
    }
    ring.wait(min_complete, timeout_ns)
}

/// `ring_register(handle, kind, items, count)`.
fn ring_register(
    process: *mut process::Process,
    handle_raw: u64,
    kind: u64,
    items_pointer: u64,
    count: u64,
) -> Result<u64, Error> {
    let (object, rights) = resolve_object(process, handle_raw)?;
    if !rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let crate::kobject::KernelObject::Ring(ring) = object else {
        return Err(Error::Einval);
    };
    let kind = u32::try_from(kind).map_err(|_| Error::Einval)?;
    if kind == centaur_abi::RING_REGISTER_UNREGISTER_BUFFERS {
        ring.unregister_buffers(process)?;
        return Ok(0);
    }
    if kind == centaur_abi::RING_REGISTER_UNREGISTER_FILES {
        ring.unregister_files();
        return Ok(0);
    }
    let count = usize::try_from(count).map_err(|_| Error::Einval)?;
    if count == 0 {
        return Err(Error::Einval);
    }
    if kind == centaur_abi::RING_REGISTER_FILES {
        if count > ring::MAX_FIXED_FILES {
            return Err(Error::Einval);
        }
        let mut handles = alloc::vec![0u64; count];
        let byte_len = count.checked_mul(8).ok_or(Error::Einval)?;
        // SAFETY: `handles` is a live `Vec<u64>` covering `byte_len` bytes.
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(handles.as_mut_ptr().cast::<u8>(), byte_len) };
        mm::usercopy::copy_from_user(bytes, items_pointer).map_err(|_| Error::Efault)?;
        ring.register_files(process, &handles)?;
        return Ok(0);
    }
    if kind != centaur_abi::RING_REGISTER_BUFFERS {
        return Err(Error::Einval);
    }
    if count > 64 {
        return Err(Error::Einval);
    }
    let buffers_pointer = items_pointer;
    let mut buffers = alloc::vec![RingBuffer::default(); count];
    let byte_len = count
        .checked_mul(core::mem::size_of::<RingBuffer>())
        .ok_or(Error::Einval)?;
    // SAFETY: `buffers` is a live `Vec<RingBuffer>` and the byte slice covers
    // its whole allocation.
    let bytes =
        unsafe { core::slice::from_raw_parts_mut(buffers.as_mut_ptr().cast::<u8>(), byte_len) };
    mm::usercopy::copy_from_user(bytes, buffers_pointer).map_err(|_| Error::Efault)?;
    ring.register(process, &buffers)?;
    Ok(0)
}

/// `wait_many(handles, count, mask, timeout_ns)`.
fn wait_many_call(
    process: *mut process::Process,
    handles_pointer: u64,
    count: u64,
    mask: u64,
    timeout_ns: u64,
) -> Result<u64, Error> {
    let count = usize::try_from(count).map_err(|_| Error::Einval)?;
    if count == 0 || count > WAIT_MANY_MAX {
        return Err(Error::Einval);
    }
    let mut handles = alloc::vec![0u64; count];
    let byte_len = count.checked_mul(8).ok_or(Error::Einval)?;
    // SAFETY: `handles` is a live `Vec<u64>` and the byte slice covers it.
    let bytes =
        unsafe { core::slice::from_raw_parts_mut(handles.as_mut_ptr().cast::<u8>(), byte_len) };
    mm::usercopy::copy_from_user(bytes, handles_pointer).map_err(|_| Error::Efault)?;
    crate::wait_many::wait_many(process, &handles, mask, timeout_ns)
}

/// Convert a VFS file kind to the ABI discriminant.
/// `net_acquire(remote_ptr, remote_len, listen_ptr, listen_len)`: create a
/// `Net` capability for PID 1.
///
/// Zero lengths preserve the historical unrestricted capability. Otherwise the
/// remote string is newline-separated `CIDR:port` rules and the listen string
/// is comma- or whitespace-separated ports. The kernel rejects malformed
/// scopes; PID 1 is trusted to pass the attenuated manifest/policy result.
fn net_acquire(
    process: *mut process::Process,
    remote_pointer: u64,
    remote_len: u64,
    listen_pointer: u64,
    listen_len: u64,
) -> Result<u64, Error> {
    use alloc::sync::Arc;
    use centaur_cap::{Handle, Rights};
    use centaur_net::policy::NetRule;

    use crate::kobject::KernelObject;
    use crate::socket::NetCap;

    if process.is_null() {
        return Err(Error::Eperm);
    }
    // SAFETY: the syscall runs on behalf of this live process.
    if unsafe { (*process).pid } != 1 {
        return Err(Error::Eperm);
    }
    let mut remote = Vec::new();
    if remote_len != 0 {
        let text = copy_path(remote_pointer, remote_len)?;
        for line in text.split(['\n', ',']) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let rule = NetRule::parse(line).ok_or(Error::Einval)?;
            remote.push(rule);
        }
    }
    let mut listen = Vec::new();
    if listen_len != 0 {
        let text = copy_path(listen_pointer, listen_len)?;
        for field in text.split([' ', ',', '\n']) {
            let field = field.trim();
            if field.is_empty() {
                continue;
            }
            let port = field.parse::<u16>().map_err(|_| Error::Einval)?;
            if port == 0 {
                return Err(Error::Einval);
            }
            listen.push(port);
        }
    }
    let any = remote.is_empty() && listen.is_empty();
    let rights = Rights::READ
        | Rights::DUP
        | Rights::TRANSFER
        | Rights::from_bits_retain(centaur_abi::RIGHT_CONNECT as u32)
        | Rights::from_bits_retain(centaur_abi::RIGHT_ACCEPT as u32)
        | Rights::from_bits_retain(centaur_abi::RIGHT_BIND as u32)
        | Rights::from_bits_retain(centaur_abi::RIGHT_LISTEN as u32)
        | Rights::from_bits_retain(centaur_abi::RIGHT_SEND as u32)
        | Rights::from_bits_retain(centaur_abi::RIGHT_RECV as u32);
    // SAFETY: PID 1 owns the handle table being mutated.
    let handle: Handle = unsafe {
        (*process).handles.insert(
            KernelObject::Net(Arc::new(NetCap::new(remote, listen, any))),
            rights,
        )
    };
    Ok(handle.to_raw())
}

/// `trace_acquire`: create the tracing capability for PID 1.
fn trace_acquire(process: *mut process::Process) -> Result<u64, Error> {
    use alloc::sync::Arc;

    use crate::kobject::{KernelObject, TraceCap};

    if process.is_null() {
        return Err(Error::Eperm);
    }
    // SAFETY: the syscall runs on behalf of this live process.
    if unsafe { (*process).pid } != 1 {
        return Err(Error::Eperm);
    }
    // SAFETY: PID 1 owns the handle table and insert_handle serialises it.
    let handle = unsafe {
        process::insert_handle(
            process,
            KernelObject::Trace(Arc::new(TraceCap)),
            Rights::TRACE | Rights::DUP | Rights::TRANSFER,
        )?
    };
    Ok(handle.to_raw())
}

/// `trace_ctl(handle, op, buffer, length)`.
///
/// The handle must carry [`Rights::TRACE`]. Recording, clearing, and reading
/// all go through the same capability so an unprivileged process cannot infer
/// kernel activity from the trace rings.
fn trace_ctl(
    process: *mut process::Process,
    handle_raw: u64,
    op: u64,
    buffer: u64,
    length: u64,
) -> Result<u64, Error> {
    use centaur_abi::{
        TraceEvent, TraceName, TRACE_OP_CLEAR, TRACE_OP_DUMP, TRACE_OP_INFO, TRACE_OP_NAMES,
        TRACE_OP_OFF, TRACE_OP_ON,
    };

    let (object, rights) = resolve_object(process, handle_raw)?;
    if !rights.contains(Rights::TRACE) || !matches!(object, crate::kobject::KernelObject::Trace(_))
    {
        return Err(Error::Eperm);
    }

    match u32::try_from(op).map_err(|_| Error::Einval)? {
        TRACE_OP_ON => Ok(u64::from(crate::hoofprint::enable())),
        TRACE_OP_OFF => Ok(u64::from(crate::hoofprint::disable())),
        TRACE_OP_CLEAR => {
            crate::hoofprint::clear();
            Ok(0)
        }
        TRACE_OP_INFO => {
            let info = crate::hoofprint::info();
            let bytes = as_bytes(&info);
            mm::usercopy::copy_to_user(buffer, bytes).map_err(|_| Error::Efault)?;
            Ok(bytes.len() as u64)
        }
        TRACE_OP_DUMP => {
            let capacity = usize::try_from(length / 32).map_err(|_| Error::Einval)?;
            let capacity = capacity.min(crate::hoofprint::MAX_DUMP_EVENTS);
            if capacity == 0 {
                return Err(Error::Einval);
            }
            let mut events = alloc::vec![TraceEvent::default(); capacity];
            let written = crate::hoofprint::dump_into(&mut events).ok_or(Error::Eoverflow)?;
            let bytes = count_bytes(&events, written);
            mm::usercopy::copy_to_user(buffer, bytes).map_err(|_| Error::Efault)?;
            Ok(written as u64)
        }
        TRACE_OP_NAMES => {
            let capacity = usize::try_from(length / 40).map_err(|_| Error::Einval)?;
            let capacity = capacity.min(64);
            if capacity == 0 {
                return Err(Error::Einval);
            }
            let mut names = alloc::vec![TraceName::default(); capacity];
            let total = crate::hoofprint::names_into(&mut names);
            let written = total.min(capacity);
            let count = written
                .checked_mul(core::mem::size_of::<TraceName>())
                .ok_or(Error::Einval)?;
            // SAFETY: `names` is a live vector of `TraceName` and `count`
            // covers at most its initialised elements.
            let bytes = unsafe { core::slice::from_raw_parts(names.as_ptr().cast::<u8>(), count) };
            mm::usercopy::copy_to_user(buffer, bytes).map_err(|_| Error::Efault)?;
            Ok(total as u64)
        }
        _ => Err(Error::Einval),
    }
}

/// The initialised prefix of a slice as bytes.
fn count_bytes<T>(values: &[T], count: usize) -> &[u8] {
    let length = count.min(values.len()) * core::mem::size_of::<T>();
    // SAFETY: `length` covers only initialised elements of `values`.
    unsafe { core::slice::from_raw_parts(values.as_ptr().cast::<u8>(), length) }
}

/// `crash_read(handle, buffer, length)`: copy the previous boot's crash record.
fn crash_read(
    process: *mut process::Process,
    handle_raw: u64,
    buffer: u64,
    length: u64,
) -> Result<u64, Error> {
    let (object, rights) = resolve_object(process, handle_raw)?;
    if !rights.contains(Rights::TRACE) || !matches!(object, crate::kobject::KernelObject::Trace(_))
    {
        return Err(Error::Eperm);
    }
    let capacity = usize::try_from(length)
        .map_err(|_| Error::Einval)?
        .min(crate::crash::CRASH_BYTES);
    if capacity == 0 {
        return Err(Error::Einval);
    }
    let mut record = alloc::vec![0u8; capacity];
    let count = crate::crash::read_record(&mut record)?;
    mm::usercopy::copy_to_user(buffer, &record[..count]).map_err(|_| Error::Efault)?;
    Ok(count as u64)
}

fn socket_create(process: *mut process::Process, net: u64, kind: u64) -> Result<u64, Error> {
    if kind != u64::from(centaur_abi::SOCKET_KIND_TCP) {
        return Err(Error::Einval);
    }
    let net = socket::resolve_net(process, net, centaur_abi::RIGHT_READ)?;
    // SAFETY: `process` is live.
    // SAFETY: `process` is the live process of the calling thread.
    if unsafe { process::count_handles_of_kind(process, crate::kobject::KIND_SOCKET) }
        >= crate::limits::MAX_SOCKETS_PER_PROCESS
        // SAFETY: `process` is the live process of the calling thread.
        || unsafe { process::handle_count(process) } >= crate::limits::MAX_HANDLES_PER_PROCESS
    {
        return Err(Error::Enomem);
    }
    let entry = socket::create(net).ok_or(Error::Enfile)?;
    socket::insert_socket(process, entry)
}

fn socket_connect(
    process: *mut process::Process,
    handle: u64,
    address: u64,
    port: u64,
) -> Result<u64, Error> {
    let entry = socket::resolve_socket(process, handle, centaur_abi::RIGHT_CONNECT)?;
    let port = u16::try_from(port).map_err(|_| Error::Einval)?;
    let address = centaur_net::Ipv4Addr::from_u32(address as u32);
    socket::connect(&entry, centaur_net::tcp::Endpoint::new(address, port))?;
    Ok(0)
}

fn socket_bind(process: *mut process::Process, handle: u64, port: u64) -> Result<u64, Error> {
    let entry = socket::resolve_socket(process, handle, centaur_abi::RIGHT_BIND)?;
    let port = u16::try_from(port).map_err(|_| Error::Einval)?;
    Ok(u64::from(socket::bind(&entry, port)?))
}

fn socket_listen(process: *mut process::Process, handle: u64) -> Result<u64, Error> {
    let entry = socket::resolve_socket(process, handle, centaur_abi::RIGHT_LISTEN)?;
    socket::listen(&entry)?;
    Ok(0)
}

fn socket_accept(process: *mut process::Process, handle: u64) -> Result<u64, Error> {
    let entry = socket::resolve_socket(process, handle, centaur_abi::RIGHT_ACCEPT)?;
    // SAFETY: `process` is the live process of the calling thread.
    if unsafe { process::count_handles_of_kind(process, crate::kobject::KIND_SOCKET) }
        >= crate::limits::MAX_SOCKETS_PER_PROCESS
    {
        return Err(Error::Enomem);
    }
    let child = socket::accept(&entry)?;
    socket::insert_socket(process, child)
}

fn socket_send(
    process: *mut process::Process,
    handle: u64,
    address: u64,
    length: u64,
) -> Result<u64, Error> {
    use centaur_abi::CHANNEL_MAX_BYTES;
    let entry = socket::resolve_socket(process, handle, centaur_abi::RIGHT_SEND)?;
    let length = usize::try_from(length).map_err(|_| Error::Einval)?;
    if length > CHANNEL_MAX_BYTES as usize * 16 {
        return Err(Error::Einval);
    }
    let mut scratch = [0u8; 4096];
    let mut sent = 0usize;
    while sent < length {
        let chunk = (length - sent).min(scratch.len());
        socket::copy_from_user(&mut scratch[..chunk], address + sent as u64)?;
        let count = socket::send(&entry, &scratch[..chunk])?;
        sent += count;
        if count < chunk {
            break;
        }
    }
    Ok(sent as u64)
}

fn socket_recv(
    process: *mut process::Process,
    handle: u64,
    address: u64,
    length: u64,
) -> Result<u64, Error> {
    let entry = socket::resolve_socket(process, handle, centaur_abi::RIGHT_RECV)?;
    let length = usize::try_from(length).map_err(|_| Error::Einval)?;
    let mut scratch = [0u8; 4096];
    let chunk = length.min(scratch.len());
    let count = socket::recv(&entry, &mut scratch[..chunk])?;
    socket::copy_to_user(address, &scratch[..count])?;
    Ok(count as u64)
}

fn socket_close(process: *mut process::Process, handle: u64) -> Result<u64, Error> {
    let entry = socket::resolve_socket(process, handle, 0)?;
    socket::close(&entry)?;
    Ok(0)
}

fn net_info(
    process: *mut process::Process,
    net: u64,
    address: u64,
    length: u64,
) -> Result<u64, Error> {
    socket::resolve_net(process, net, centaur_abi::RIGHT_READ)?;
    let interface = crate::net::interface().ok_or(Error::Eio)?;
    let statistics = crate::net::statistics();
    let (rx, tx) = crate::virtio_net::counters();
    let info = centaur_abi::NetInfo {
        mac: interface.mac.0,
        ip: interface.ip.0,
        prefix: interface.prefix,
        reserved: 0,
        gateway: interface.gateway.0,
        dns: interface.dns.0,
        mtu: 1500,
        arp_entries: statistics.arp_entries as u32,
        dns_entries: statistics.dns_entries as u32,
        fragments_dropped: statistics.fragments_dropped,
        rx_frames: rx,
        tx_frames: tx,
    };
    let size = core::mem::size_of::<centaur_abi::NetInfo>();
    if length < size as u64 {
        return Err(Error::Einval);
    }
    // SAFETY: `info` is a live `repr(C)` value and `size` is exactly its size;
    // the slice is only read and does not outlive `info`.
    let bytes = unsafe { core::slice::from_raw_parts((&info as *const _) as *const u8, size) };
    socket::copy_to_user(address, bytes)?;
    Ok(size as u64)
}

fn net_ping(
    process: *mut process::Process,
    net: u64,
    address: u64,
    timeout_ms: u64,
) -> Result<u64, Error> {
    let cap = socket::resolve_net(process, net, centaur_abi::RIGHT_READ)?;
    let destination = centaur_net::Ipv4Addr::from_u32(address as u32);
    if !cap.allows_ping(destination) {
        return Err(Error::Ecapdenied);
    }
    let sequence = (crate::timer::ticks() & 0xFFFF) as u16;
    let rtt = crate::net::ping(destination, 0xCAFE, sequence, timeout_ms.min(10_000))
        .ok_or(Error::Etimeout)?;
    Ok(u64::from(rtt))
}

fn net_resolve(
    process: *mut process::Process,
    net: u64,
    address: u64,
    length: u64,
) -> Result<u64, Error> {
    socket::resolve_net(process, net, centaur_abi::RIGHT_READ)?;
    let length = usize::try_from(length).map_err(|_| Error::Einval)?;
    if length == 0 || length > 255 {
        return Err(Error::Einval);
    }
    let mut name = [0u8; 255];
    socket::copy_from_user(&mut name[..length], address)?;
    let name = core::str::from_utf8(&name[..length]).map_err(|_| Error::Einval)?;
    let resolved = crate::net::resolve_name(name, 5_000).ok_or(Error::Enoent)?;
    Ok(u64::from(resolved.to_u32()))
}

fn kind_number(kind: centaur_vfs::FileType) -> u32 {
    match kind {
        centaur_vfs::FileType::File => FILE_KIND_FILE,
        centaur_vfs::FileType::Directory => FILE_KIND_DIRECTORY,
    }
}

/// Sleep for the duration in the user [`Timespec`] at `pointer`.
fn nanosleep(pointer: u64) -> Result<u64, Error> {
    let mut bytes = [0u8; core::mem::size_of::<Timespec>()];
    mm::usercopy::copy_from_user(&mut bytes, pointer).map_err(|_| Error::Efault)?;
    // SAFETY: `bytes` holds 16 bytes copied from user memory and `Timespec` is
    // `repr(C)` with two `u64` fields (16 bytes, no padding), so reading it
    // unaligned is sound regardless of the buffer's alignment.
    let timespec: Timespec =
        unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<Timespec>()) };
    if timespec.nsec >= 1_000_000_000 {
        return Err(Error::Einval);
    }
    let nanos = timespec
        .sec
        .saturating_mul(1_000_000_000)
        .saturating_add(timespec.nsec);
    sched::sleep_ns(nanos);
    if crate::thread::interrupted() {
        return Err(Error::Eintr);
    }
    Ok(0)
}

/// Drive the dispatcher with a synthetic frame and return the result.
#[cfg(feature = "selftest")]
fn dispatch(number: u64, rdi: u64, rsi: u64, rdx: u64, r10: u64, r8: u64, r9: u64) -> u64 {
    let mut frame = TrapFrame {
        rax: number,
        rdi,
        rsi,
        rdx,
        r10,
        r8,
        r9,
        ..TrapFrame::default()
    };
    syscall_dispatch(&mut frame);
    frame.rax
}

/// Run the syscall self-tests: a bad number returns `ENOSYS` and a bad pointer
/// returns `EFAULT`, both without panicking, while `yield` and `getpid` return
/// success. Returns `true` when every result matches.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let mut passed = true;

    // Unknown syscall number -> ENOSYS.
    passed &= dispatch(u64::MAX, 0, 0, 0, 0, 0, 0) == Error::Enosys.to_ret() as u64;

    // debug_write with an unmapped user pointer -> EFAULT, no panic.
    passed &= dispatch(Syscall::DebugWrite.number(), 0x10, 8, 0, 0, 0, 0)
        == Error::Efault.to_ret() as u64;

    // yield -> 0.
    passed &= dispatch(Syscall::Yield.number(), 0, 0, 0, 0, 0, 0) == 0;

    // getpid -> placeholder pid 0.
    passed &= dispatch(Syscall::GetPid.number(), 0, 0, 0, 0, 0, 0) == 0;

    // The scheduler must have recorded a kernel stack for the syscall entry.
    passed &= crate::percpu::kernel_stack() != 0;

    if passed {
        crate::kqtest!("QTEST: syscall ok");
    }
    passed
}
