//! System calls: entry, dispatch, and the v0 syscall set.
//!
//! The assembly entry in `arch/syscall.s` is installed through the `LSTAR` MSR
//! and builds a [`TrapFrame`](centaur_cpu::TrapFrame) before calling
//! [`syscall_dispatch`]. The dispatcher is a pure function of the frame, so a
//! kernel self-test can drive it directly with a synthetic frame and assert the
//! error conventions without entering ring 3.
//!
//! The v0 syscalls operate at the thread level: there is no process model until
//! `MG 5.2`, so [`Syscall::GetPid`] returns a placeholder and [`Syscall::Exit`]
//! terminates the calling thread.

use centaur_abi::{
    Error, InputEvent, Syscall, Timespec, FILE_KIND_DIRECTORY, FILE_KIND_FILE, SEEK_CUR, SEEK_END,
    SEEK_SET,
};
use centaur_cap::{Handle, Rights};
use centaur_cpu::TrapFrame;
use centaur_log::info;
use centaur_vfs::{FileHandle, SeekFrom};

use crate::{cap, console, cpu, fs, input, mm, process, sched};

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
    let efer = cpu::rdmsr(EFER);
    cpu::wrmsr(EFER, efer | EFER_SCE);
    cpu::wrmsr(STAR, STAR_VALUE);
    cpu::wrmsr(LSTAR, syscall_entry as *const () as usize as u64);
    cpu::wrmsr(SFMASK, SFMASK_VALUE);

    let sce = cpu::rdmsr(EFER) & EFER_SCE != 0;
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

/// The Rust side of the assembly entry.
///
/// Reads the syscall number and arguments from `frame`, dispatches, and stores
/// the result in `frame.rax` (the signed `i64` convention from `centaur-abi`).
#[no_mangle]
pub extern "C" fn syscall_dispatch(frame: &mut TrapFrame) {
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
        Some(Syscall::ProcSpawn) => {
            process::proc_spawn(process::current_process(), frame.rdi, frame.rsi, frame.rdx)
        }
        Some(Syscall::Wait) => process::wait(process::current_process(), frame.rdi),
        Some(Syscall::Kill) => process::kill(process::current_process(), frame.rdi),
        Some(Syscall::ThreadCreate) => {
            process::thread_create(process::current_process(), frame.rdi)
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
        Some(Syscall::Read) => file_read(cap::current_process(), frame.rdi, frame.rsi, frame.rdx),
        Some(Syscall::Write) => file_write(cap::current_process(), frame.rdi, frame.rsi, frame.rdx),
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
        None => Err(Error::Enosys),
    };
    frame.rax = encode(result);
}

/// Encode a syscall result into the signed `i64` return convention.
fn encode(result: Result<u64, Error>) -> u64 {
    match result {
        Ok(value) => value,
        Err(error) => error.to_ret() as u64,
    }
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
    // SAFETY: the calling thread owns the process handle table; this clone
    // releases the borrow before any user memory is touched.
    let object = unsafe { (*process).handles.get(handle) }
        .cloned()
        .ok_or(Error::Ebadf)?;
    // SAFETY: as above; `rights` only reads the table entry.
    let rights = unsafe { (*process).handles.rights(handle) }.ok_or(Error::Ebadf)?;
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
    // SAFETY: the calling thread owns the process handle table; this clone
    // releases the borrow before any user memory is touched.
    let object = unsafe { (*process).handles.get(handle) }
        .cloned()
        .ok_or(Error::Ebadf)?;
    // SAFETY: as above; `rights` only reads the table entry.
    let rights = unsafe { (*process).handles.rights(handle) }.ok_or(Error::Ebadf)?;
    let crate::kobject::KernelObject::File(file) = object else {
        return Err(Error::Einval);
    };
    Ok((file, rights))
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
        // SAFETY: `process` is live; the syscall runs on its owning thread.
        unsafe {
            (*process).handles.insert(
                crate::kobject::KernelObject::File(alloc::sync::Arc::new(file)),
                rights,
            )
        }
    };
    Ok(handle.to_raw())
}

/// `read(handle, buffer, len)`: copy file bytes to user memory.
fn file_read(
    process: *mut process::Process,
    handle_raw: u64,
    buffer: u64,
    len: u64,
) -> Result<u64, Error> {
    let (file, rights) = resolve_file(process, handle_raw)?;
    if !rights.contains(Rights::READ) {
        return Err(Error::Eperm);
    }
    let mut remaining = usize::try_from(len).map_err(|_| Error::Einval)?;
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
        mm::usercopy::copy_to_user(destination, &scratch[..count]).map_err(|_| Error::Efault)?;
        offset += count as u64;
        total += count;
        remaining -= count;
        if count < chunk {
            break;
        }
    }
    Ok(total as u64)
}

/// `write(handle, buffer, len)`: copy user bytes into a file.
fn file_write(
    process: *mut process::Process,
    handle_raw: u64,
    buffer: u64,
    len: u64,
) -> Result<u64, Error> {
    let (file, rights) = resolve_file(process, handle_raw)?;
    if !rights.contains(Rights::WRITE) {
        return Err(Error::Eperm);
    }
    let mut remaining = usize::try_from(len).map_err(|_| Error::Einval)?;
    let mut offset = 0u64;
    let mut scratch = [0u8; FILE_IO_CHUNK];
    let mut total = 0usize;
    while remaining > 0 {
        let chunk = remaining.min(FILE_IO_CHUNK);
        let source = buffer.checked_add(offset).ok_or(Error::Efault)?;
        mm::usercopy::copy_from_user(&mut scratch[..chunk], source).map_err(|_| Error::Efault)?;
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

/// Convert a VFS file kind to the ABI discriminant.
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
    Ok(0)
}

/// Drive the dispatcher with a synthetic frame and return the result.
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
        crate::kprintln!("QTEST: syscall ok");
    }
    passed
}
