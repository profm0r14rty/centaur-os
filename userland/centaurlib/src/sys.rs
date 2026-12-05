//! Raw system-call wrappers.
//!
//! Every wrapper takes and returns the kernel's signed convention. Use
//! [`crate::error::check`] to turn a return value into a [`Result`].

use centaur_abi::{
    ChannelHandle, FileStat, MemoryInfo, RingBuffer, RingSetup, SpawnInfo, Syscall, Timespec,
    WallClock,
};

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

/// Issue an arbitrary system call with six raw argument words.
///
/// This is the escape hatch used by `sysfuzz`. It is safe to call from
/// userland: the kernel validates every pointer, handle, and length, and a bad
/// argument returns an errno instead of faulting the caller.
pub fn raw(number: u64, args: [u64; 6]) -> i64 {
    // SAFETY: `syscall` is the architecturally defined system-call instruction;
    // it cannot fault for a well-formed number and arguments, and the kernel
    // validates any pointers it receives.
    unsafe { syscall(number, args) as i64 }
}

/// Write `bytes` to the kernel debug console.
pub fn debug_write(bytes: &[u8]) -> i64 {
    // SAFETY: the kernel validates `bytes`.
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
    loop {
        crate::yield_now();
    }
}

/// Yield the CPU to the scheduler.
pub fn yield_now() {
    // SAFETY: the syscall is safe to issue.
    unsafe {
        syscall(Syscall::Yield.number(), [0; 6]);
    }
}

/// Sleep for `timespec`.
pub fn nanosleep(timespec: &Timespec) -> i64 {
    // SAFETY: the kernel validates the pointer.
    unsafe {
        syscall(
            Syscall::Nanosleep.number(),
            [timespec as *const Timespec as u64, 0, 0, 0, 0, 0],
        ) as i64
    }
}

/// Sleep for `nanos` nanoseconds, splitting into seconds as needed.
pub fn sleep_ns(nanos: u64) {
    let timespec = Timespec {
        sec: nanos / 1_000_000_000,
        nsec: nanos % 1_000_000_000,
    };
    let _ = nanosleep(&timespec);
}

/// Return the calling process identifier.
pub fn getpid() -> u64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::GetPid.number(), [0; 6]) }
}

/// Open `path` relative to directory capability `dir`.
pub fn open_at(dir: u64, path: &[u8], flags: u32, rights: u64) -> i64 {
    // SAFETY: the kernel validates `path`.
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
    // SAFETY: the kernel validates `buffer`.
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

/// Write `data` to a file capability.
pub fn write(handle: u64, data: &[u8]) -> i64 {
    // SAFETY: the kernel validates `data`.
    unsafe {
        syscall(
            Syscall::Write.number(),
            [handle, data.as_ptr() as u64, data.len() as u64, 0, 0, 0],
        ) as i64
    }
}

/// Seek a file capability.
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
    // SAFETY: the kernel writes at most a `FileStat`.
    unsafe {
        syscall(
            Syscall::Stat.number(),
            [handle, stat as *mut FileStat as u64, 0, 0, 0, 0],
        ) as i64
    }
}

/// Read one directory entry. Returns the next cursor (zero at end).
pub fn readdir(handle: u64, cursor: u64, buffer: &mut [u8]) -> i64 {
    // SAFETY: the kernel bounds the copy by `buffer.len()`.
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

/// Read up to `events.len()` input events from an input-device capability.
pub fn input_read(handle: u64, events: &mut [centaur_abi::InputEvent]) -> i64 {
    // SAFETY: the kernel bounds the copy by `events.len()`.
    unsafe {
        syscall(
            Syscall::InputRead.number(),
            [
                handle,
                events.as_mut_ptr() as u64,
                events.len() as u64,
                0,
                0,
                0,
            ],
        ) as i64
    }
}

/// Terminate only the calling thread. Never returns.
pub fn thread_exit() -> ! {
    // SAFETY: the syscall is safe to issue.
    unsafe {
        syscall(Syscall::ThreadExit.number(), [0; 6]);
    }
    loop {
        yield_now();
    }
}

/// Create a directory relative to a directory capability.
pub fn mkdir(dir: u64, path: &[u8]) -> i64 {
    // SAFETY: the kernel validates `path`.
    unsafe {
        syscall(
            Syscall::Mkdir.number(),
            [dir, path.as_ptr() as u64, path.len() as u64, 0, 0, 0],
        ) as i64
    }
}

/// Remove a file or empty directory relative to a directory capability.
pub fn unlink(dir: u64, path: &[u8]) -> i64 {
    // SAFETY: the kernel validates `path`.
    unsafe {
        syscall(
            Syscall::Unlink.number(),
            [dir, path.as_ptr() as u64, path.len() as u64, 0, 0, 0],
        ) as i64
    }
}

/// Rename `old_path` in `old_dir` to `new_path` in `new_dir`.
pub fn rename(old_dir: u64, old_path: &[u8], new_dir: u64, new_path: &[u8]) -> i64 {
    // SAFETY: the kernel validates both paths.
    unsafe {
        syscall(
            Syscall::Rename.number(),
            [
                old_dir,
                old_path.as_ptr() as u64,
                old_path.len() as u64,
                new_dir,
                new_path.as_ptr() as u64,
                new_path.len() as u64,
            ],
        ) as i64
    }
}

/// Create a hard link to `old_path` in `old_dir` at `new_path` in `new_dir`.
pub fn link(old_dir: u64, old_path: &[u8], new_dir: u64, new_path: &[u8]) -> i64 {
    // SAFETY: the kernel validates both paths.
    unsafe {
        syscall(
            Syscall::Link.number(),
            [
                old_dir,
                old_path.as_ptr() as u64,
                old_path.len() as u64,
                new_dir,
                new_path.as_ptr() as u64,
                new_path.len() as u64,
            ],
        ) as i64
    }
}

/// Revoke a capability and every capability delegated from it.
pub fn cap_revoke(handle: u64) -> i64 {
    // SAFETY: the syscall validates the handle.
    unsafe { syscall(Syscall::CapRevoke.number(), [handle, 0, 0, 0, 0, 0]) as i64 }
}

/// Create a CentaurFS snapshot.
pub fn snapshot_create(root: u64, name: &[u8]) -> i64 {
    // SAFETY: the kernel validates `name`.
    unsafe {
        syscall(
            Syscall::SnapshotCreate.number(),
            [root, name.as_ptr() as u64, name.len() as u64, 0, 0, 0],
        ) as i64
    }
}

/// List CentaurFS snapshots as newline-separated names.
pub fn snapshot_list(root: u64, buffer: &mut [u8]) -> i64 {
    // SAFETY: the kernel bounds the copy.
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
    // SAFETY: the kernel validates `name`.
    unsafe {
        syscall(
            Syscall::SnapshotRollback.number(),
            [root, name.as_ptr() as u64, name.len() as u64, 0, 0, 0],
        ) as i64
    }
}

/// Delete a CentaurFS snapshot.
pub fn snapshot_delete(root: u64, name: &[u8]) -> i64 {
    // SAFETY: the kernel validates `name`.
    unsafe {
        syscall(
            Syscall::SnapshotDelete.number(),
            [root, name.as_ptr() as u64, name.len() as u64, 0, 0, 0],
        ) as i64
    }
}

/// Query a handle's object kind (low 32 bits) and rights (high 32 bits).
pub fn cap_info(handle: u64) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::CapInfo.number(), [handle, 0, 0, 0, 0, 0]) as i64 }
}

/// Drop a capability handle.
pub fn cap_drop(handle: u64) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::CapDrop.number(), [handle, 0, 0, 0, 0, 0]) as i64 }
}

/// Duplicate a handle with attenuated rights.
pub fn cap_dup(handle: u64, rights: u64) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::CapDup.number(), [handle, rights, 0, 0, 0, 0]) as i64 }
}

/// Create a pipe and fill `handles` with `[read, write]`.
pub fn pipe_create(handles: &mut [u64; 2]) -> i64 {
    // SAFETY: the kernel writes exactly two handles.
    unsafe {
        syscall(
            Syscall::PipeCreate.number(),
            [handles.as_mut_ptr() as u64, 0, 0, 0, 0, 0],
        ) as i64
    }
}

/// Create a channel and fill `handles` with both endpoints.
pub fn channel_create(handles: &mut [u64; 2]) -> i64 {
    // SAFETY: the kernel writes exactly two handles.
    unsafe {
        syscall(
            Syscall::ChannelCreate.number(),
            [handles.as_mut_ptr() as u64, 0, 0, 0, 0, 0],
        ) as i64
    }
}

/// Send a message on a channel endpoint.
pub fn channel_send(handle: u64, data: &[u8], handles: &[ChannelHandle], flags: u32) -> i64 {
    // SAFETY: the kernel validates both buffers and their lengths.
    unsafe {
        syscall(
            Syscall::ChannelSend.number(),
            [
                handle,
                data.as_ptr() as u64,
                data.len() as u64,
                handles.as_ptr() as u64,
                handles.len() as u64,
                flags as u64,
            ],
        ) as i64
    }
}

/// Receive a message from a channel endpoint.
pub fn channel_recv(handle: u64, data: &mut [u8], handles: &mut [u64], flags: u32) -> i64 {
    // SAFETY: the kernel bounds both copies by the provided lengths.
    unsafe {
        syscall(
            Syscall::ChannelRecv.number(),
            [
                handle,
                data.as_mut_ptr() as u64,
                data.len() as u64,
                handles.as_mut_ptr() as u64,
                handles.len() as u64,
                flags as u64,
            ],
        ) as i64
    }
}

/// Create a manual-reset signal object.
pub fn signal_create() -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::SignalCreate.number(), [0; 6]) as i64 }
}

/// Set a signal and wake every waiter.
pub fn signal_set(handle: u64) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::SignalSet.number(), [handle, 0, 0, 0, 0, 0]) as i64 }
}

/// Clear a signal.
pub fn signal_clear(handle: u64) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::SignalClear.number(), [handle, 0, 0, 0, 0, 0]) as i64 }
}

/// Wait for a signal, or until `timeout_ns` elapses.
pub fn signal_wait(handle: u64, timeout_ns: u64) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe {
        syscall(
            Syscall::SignalWait.number(),
            [handle, timeout_ns, 0, 0, 0, 0],
        ) as i64
    }
}

/// Futex-style wait while `*address == expected`.
pub fn wait_on(address: *const u32, expected: u32, timeout_ns: u64) -> i64 {
    // SAFETY: the kernel validates the pointer.
    unsafe {
        syscall(
            Syscall::WaitOn.number(),
            [address as u64, expected as u64, timeout_ns, 0, 0, 0],
        ) as i64
    }
}

/// Futex-style wake of up to `n` waiters.
pub fn wake(address: *const u32, n: u32) -> i64 {
    // SAFETY: the kernel validates the pointer.
    unsafe {
        syscall(
            Syscall::Wake.number(),
            [address as u64, n as u64, 0, 0, 0, 0],
        ) as i64
    }
}

/// Create a zeroed VMO of `size` bytes.
pub fn vmo_create(size: u64, flags: u32) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe {
        syscall(
            Syscall::VmoCreate.number(),
            [size, flags as u64, 0, 0, 0, 0],
        ) as i64
    }
}

/// Map a VMO range into the calling process.
pub fn vmo_map(handle: u64, address: u64, offset: u64, length: u64, prot: u32) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe {
        syscall(
            Syscall::VmoMap.number(),
            [handle, address, offset, length, prot as u64, 0],
        ) as i64
    }
}

/// Unmap a VMO range.
pub fn vmo_unmap(handle: u64, address: u64, length: u64) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe {
        syscall(
            Syscall::VmoUnmap.number(),
            [handle, address, length, 0, 0, 0],
        ) as i64
    }
}

/// Copy bytes out of a VMO.
pub fn vmo_read(handle: u64, offset: u64, buffer: &mut [u8]) -> i64 {
    // SAFETY: the kernel bounds the copy.
    unsafe {
        syscall(
            Syscall::VmoRead.number(),
            [
                handle,
                offset,
                buffer.as_mut_ptr() as u64,
                buffer.len() as u64,
                0,
                0,
            ],
        ) as i64
    }
}

/// Copy bytes into a VMO.
pub fn vmo_write(handle: u64, offset: u64, data: &[u8]) -> i64 {
    // SAFETY: the kernel bounds the copy.
    unsafe {
        syscall(
            Syscall::VmoWrite.number(),
            [
                handle,
                offset,
                data.as_ptr() as u64,
                data.len() as u64,
                0,
                0,
            ],
        ) as i64
    }
}

/// Create a ring and receive its mapping.
pub fn ring_setup(sq_entries: u32, cq_entries: u32, setup: &mut RingSetup) -> i64 {
    ring_setup_with_pending(sq_entries, cq_entries, 0, setup)
}

/// Create a ring with an explicit pending-operation capacity.
pub fn ring_setup_with_pending(
    sq_entries: u32,
    cq_entries: u32,
    pending_cap: u32,
    setup: &mut RingSetup,
) -> i64 {
    // SAFETY: the kernel writes exactly one `RingSetup`.
    unsafe {
        syscall(
            Syscall::RingSetup.number(),
            [
                sq_entries as u64,
                cq_entries as u64,
                0,
                setup as *mut RingSetup as u64,
                pending_cap as u64,
                0,
            ],
        ) as i64
    }
}

/// Ask for a submission-queue poll thread. Requires a `RingPoll` capability.
pub fn ring_setup_sqpoll(
    sq_entries: u32,
    cq_entries: u32,
    poll_cap: u64,
    setup: &mut RingSetup,
) -> i64 {
    // SAFETY: the kernel writes exactly one `RingSetup`.
    unsafe {
        syscall(
            Syscall::RingSetup.number(),
            [
                sq_entries as u64,
                cq_entries as u64,
                centaur_abi::RING_SETUP_SQPOLL as u64,
                setup as *mut RingSetup as u64,
                0,
                poll_cap,
            ],
        ) as i64
    }
}

/// Acquire a submission-queue poll grant (PID 1 only).
pub fn ring_poll_acquire() -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::RingPollAcquire.number(), [0; 6]) as i64 }
}

/// Wait for ring completions without submitting new work.
pub fn ring_wait(handle: u64, min_complete: u64, timeout_ns: u64) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe {
        syscall(
            Syscall::RingWait.number(),
            [handle, min_complete, timeout_ns, 0, 0, 0],
        ) as i64
    }
}

/// Submit SQEs and wait for completions.
pub fn ring_enter(handle: u64, to_submit: u64, min_complete: u64, flags: u64) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe {
        syscall(
            Syscall::RingEnter.number(),
            [handle, to_submit, min_complete, flags, 0, 0],
        ) as i64
    }
}

/// Register pinned buffers with a ring.
pub fn ring_register(handle: u64, buffers: &[RingBuffer]) -> i64 {
    ring_register_kind(
        handle,
        centaur_abi::RING_REGISTER_BUFFERS,
        buffers.as_ptr() as u64,
        buffers.len() as u64,
    )
}

/// Register fixed files with a ring.
pub fn ring_register_files(handle: u64, handles: &[u64]) -> i64 {
    ring_register_kind(
        handle,
        centaur_abi::RING_REGISTER_FILES,
        handles.as_ptr() as u64,
        handles.len() as u64,
    )
}

/// Release every registered buffer or fixed file.
pub fn ring_unregister(handle: u64, kind: u32) -> i64 {
    ring_register_kind(handle, kind, 0, 0)
}

/// The shared `ring_register` entry point.
pub fn ring_register_kind(handle: u64, kind: u32, items: u64, count: u64) -> i64 {
    // SAFETY: the kernel validates the descriptors and the count.
    unsafe {
        syscall(
            Syscall::RingRegister.number(),
            [handle, kind as u64, items, count, 0, 0],
        ) as i64
    }
}

/// The synchronous no-op used by benchmarks.
pub fn nop() -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::Nop.number(), [0; 6]) as i64 }
}

/// Create a thread in the current process at `entry`.
///
/// `affinity_mask == 0` allows any online CPU. When `entry` returns, execution
/// continues at `return_to`, which must eventually call `thread_exit`.
pub fn thread_create(entry: extern "C" fn(), affinity_mask: u64, return_to: u64) -> i64 {
    // SAFETY: `entry` and `return_to` are functions in this process's address
    // space, and the kernel validates the stack it builds for them.
    unsafe {
        syscall(
            Syscall::ThreadCreate.number(),
            [entry as *const () as u64, affinity_mask, return_to, 0, 0, 0],
        ) as i64
    }
}

/// Register a test probe address (`qtest-r4` only).
pub fn tlb_probe(address: u64) -> i64 {
    // SAFETY: this is a no-copy info query; non-test kernels return EINVAL.
    unsafe {
        syscall(
            Syscall::Info.number(),
            [centaur_abi::INFO_TLB_PROBE, address, 0, 0, 0, 0],
        ) as i64
    }
}

/// Wait until one of `handles` is ready.
pub fn wait_many(handles: &[u64], mask: u64, timeout_ns: u64) -> i64 {
    // SAFETY: the kernel bounds the copy by the handle count.
    unsafe {
        syscall(
            Syscall::WaitMany.number(),
            [
                handles.as_ptr() as u64,
                handles.len() as u64,
                mask,
                timeout_ns,
                0,
                0,
            ],
        ) as i64
    }
}

/// Spawn a child process from an executable VMO.
pub fn proc_spawn(vmo: u64, info: &SpawnInfo) -> i64 {
    // SAFETY: the kernel copies every pointer in `info` before using it.
    unsafe {
        syscall(
            Syscall::ProcSpawn.number(),
            [
                vmo,
                info as *const SpawnInfo as u64,
                core::mem::size_of::<SpawnInfo>() as u64,
                0,
                0,
                0,
            ],
        ) as i64
    }
}

/// Wait for a child process handle and reap it.
pub fn wait_process(handle: u64) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::Wait.number(), [handle, 0, 0, 0, 0, 0]) as i64 }
}

/// Force-terminate a process handle.
pub fn kill(handle: u64) -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::Kill.number(), [handle, 0, 0, 0, 0, 0]) as i64 }
}

/// Flush dirty filesystem state.
pub fn sync() -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::Sync.number(), [0; 6]) as i64 }
}

/// Power off (PID 1 only).
pub fn shutdown() -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::Shutdown.number(), [0; 6]) as i64 }
}

/// Reset the machine (PID 1 only).
pub fn reboot() -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::Reboot.number(), [0; 6]) as i64 }
}

/// Query a kernel information record.
pub fn info(kind: u64, argument: u64, buffer: &mut [u8]) -> i64 {
    // SAFETY: the kernel bounds the copy by `buffer.len()`.
    unsafe {
        syscall(
            Syscall::Info.number(),
            [
                kind,
                argument,
                buffer.as_mut_ptr() as u64,
                buffer.len() as u64,
                0,
                0,
            ],
        ) as i64
    }
}

/// Tell the kernel that PID 1 reached the shell or login.
///
/// The kernel fades the boot splash out and hands the framebuffer to the text
/// console. A second call is harmless.
pub fn splash_done() -> i64 {
    let mut empty = [0u8; 0];
    info(centaur_abi::INFO_SPLASH_DONE, 0, &mut empty)
}

/// Select the kernel console sinks. Only PID 1 may call this.
pub fn set_console(serial: bool, framebuffer: bool) -> i64 {
    let mask = u64::from(serial) | (u64::from(framebuffer) << 1);
    let mut empty = [0u8; 0];
    info(centaur_abi::INFO_CONSOLE_SET, mask, &mut empty)
}

/// Read nanoseconds since boot.
pub fn uptime_ns() -> i64 {
    let mut bytes = [0u8; 8];
    let result = info(centaur_abi::INFO_UPTIME_NS, 0, &mut bytes);
    if result < 0 {
        return result;
    }
    i64::from_le_bytes(bytes)
}

/// Read the CMOS wall clock.
pub fn wall_clock() -> Option<WallClock> {
    let mut clock = WallClock::default();
    // SAFETY: `clock` is a plain `repr(C)` value and `bytes` does not outlive it.
    let bytes = unsafe { unsafe_bytes_mut(&mut clock) };
    if info(centaur_abi::INFO_WALLCLOCK, 0, bytes) < 0 {
        return None;
    }
    Some(clock)
}

/// Read physical memory totals.
pub fn memory_info() -> Option<MemoryInfo> {
    let mut info = MemoryInfo::default();
    // SAFETY: `info` is a plain `repr(C)` value and `bytes` does not outlive it.
    let bytes = unsafe { unsafe_bytes_mut(&mut info) };
    if self::info(centaur_abi::INFO_MEMORY, 0, bytes) < 0 {
        return None;
    }
    Some(info)
}

/// Read the kernel version string into a caller buffer.
pub fn version(buffer: &mut [u8]) -> i64 {
    info(centaur_abi::INFO_VERSION, 0, buffer)
}

/// Read the kernel's ABI version.
///
/// Returns the version, or a negative errno when the kernel does not implement
/// the query (an old kernel) or the buffer contract is broken.
pub fn abi_version() -> i64 {
    let mut bytes = [0u8; 4];
    // SAFETY: `bytes` is a four-byte buffer and the kernel writes at most four
    // bytes for this info kind.
    let result = info(centaur_abi::INFO_ABI_VERSION, 0, &mut bytes);
    if result < 0 {
        return result;
    }
    i64::from(u32::from_le_bytes(bytes))
}

/// Fill `buffer` with the kernel's hardware report.
pub fn hwinfo(buffer: &mut [u8]) -> i64 {
    info(centaur_abi::INFO_HWINFO, 0, buffer)
}

/// Read one process record into `buffer`.
pub fn process_info(index: u64, buffer: &mut [u8]) -> i64 {
    info(centaur_abi::INFO_PROCESS, index, buffer)
}

/// Count of live processes.
pub fn process_count() -> i64 {
    info(centaur_abi::INFO_PROCESS_COUNT, 0, &mut [])
}

/// View a plain `repr(C)` value as mutable bytes.
///
/// # Safety
///
/// The caller must not have any other reference to `value` while the bytes are
/// used.
unsafe fn unsafe_bytes_mut<T>(value: &mut T) -> &mut [u8] {
    // SAFETY: every caller passes a plain `repr(C)` value whose object
    // representation may be written by the kernel.
    unsafe {
        core::slice::from_raw_parts_mut((value as *mut T).cast::<u8>(), core::mem::size_of::<T>())
    }
}

/// Acquire the initial `Net` capability (PID 1 only).
pub fn net_acquire() -> i64 {
    // SAFETY: the syscall is safe to issue; the kernel checks the caller.
    unsafe { syscall(Syscall::NetAcquire.number(), [0; 6]) as i64 }
}

/// Acquire a scoped network capability. `remote` is newline-separated
/// `CIDR:port`; `listen` is comma-separated ports. Empty strings mean the
/// legacy unrestricted scope.
pub fn net_acquire_scoped(remote: &[u8], listen: &[u8]) -> i64 {
    // SAFETY: the kernel validates both buffers.
    unsafe {
        syscall(
            Syscall::NetAcquire.number(),
            [
                if remote.is_empty() {
                    0
                } else {
                    remote.as_ptr() as u64
                },
                remote.len() as u64,
                if listen.is_empty() {
                    0
                } else {
                    listen.as_ptr() as u64
                },
                listen.len() as u64,
                0,
                0,
            ],
        ) as i64
    }
}

/// Acquire a program-spawn allowlist capability (PID 1 only).
pub fn spawn_acquire(root: u64, programs: &[u8]) -> i64 {
    // SAFETY: the kernel validates the path list.
    unsafe {
        syscall(
            Syscall::SpawnAcquire.number(),
            [
                root,
                if programs.is_empty() {
                    0
                } else {
                    programs.as_ptr() as u64
                },
                programs.len() as u64,
                0,
                0,
                0,
            ],
        ) as i64
    }
}

/// Create a TCP socket from a `Net` handle.
pub fn socket_create(net: u64, kind: u32) -> i64 {
    // SAFETY: the kernel validates the handle.
    unsafe {
        syscall(
            Syscall::SocketCreate.number(),
            [net, u64::from(kind), 0, 0, 0, 0],
        ) as i64
    }
}

/// Connect a socket to an IPv4 address (big-endian integer) and port.
pub fn socket_connect(socket: u64, address: u32, port: u16) -> i64 {
    // SAFETY: the kernel validates the handle.
    unsafe {
        syscall(
            Syscall::SocketConnect.number(),
            [socket, u64::from(address), u64::from(port), 0, 0, 0],
        ) as i64
    }
}

/// Bind a socket to a local port (zero keeps the ephemeral port).
pub fn socket_bind(socket: u64, port: u16) -> i64 {
    // SAFETY: the kernel validates the handle.
    unsafe {
        syscall(
            Syscall::SocketBind.number(),
            [socket, u64::from(port), 0, 0, 0, 0],
        ) as i64
    }
}

/// Put a bound socket into `LISTEN`.
pub fn socket_listen(socket: u64) -> i64 {
    // SAFETY: the kernel validates the handle.
    unsafe { syscall(Syscall::SocketListen.number(), [socket, 0, 0, 0, 0, 0]) as i64 }
}

/// Accept one connection, returning a new socket handle.
pub fn socket_accept(socket: u64) -> i64 {
    // SAFETY: the kernel validates the handle.
    unsafe { syscall(Syscall::SocketAccept.number(), [socket, 0, 0, 0, 0, 0]) as i64 }
}

/// Send bytes on a socket.
pub fn socket_send(socket: u64, bytes: &[u8]) -> i64 {
    // SAFETY: the kernel validates the pointer and handle.
    unsafe {
        syscall(
            Syscall::SocketSend.number(),
            [socket, bytes.as_ptr() as u64, bytes.len() as u64, 0, 0, 0],
        ) as i64
    }
}

/// Receive bytes from a socket.
pub fn socket_recv(socket: u64, bytes: &mut [u8]) -> i64 {
    // SAFETY: the kernel validates the pointer and handle.
    unsafe {
        syscall(
            Syscall::SocketRecv.number(),
            [
                socket,
                bytes.as_mut_ptr() as u64,
                bytes.len() as u64,
                0,
                0,
                0,
            ],
        ) as i64
    }
}

/// Close a socket.
pub fn socket_close(socket: u64) -> i64 {
    // SAFETY: the kernel validates the handle.
    unsafe { syscall(Syscall::SocketClose.number(), [socket, 0, 0, 0, 0, 0]) as i64 }
}

/// Copy interface information through a `Net` handle.
pub fn net_info(net: u64, info: &mut centaur_abi::NetInfo) -> i64 {
    // SAFETY: the kernel validates the handle and pointer.
    unsafe {
        syscall(
            Syscall::NetInfo.number(),
            [
                net,
                info as *mut centaur_abi::NetInfo as u64,
                core::mem::size_of::<centaur_abi::NetInfo>() as u64,
                0,
                0,
                0,
            ],
        ) as i64
    }
}

/// Ping an IPv4 address (big-endian integer), returning the RTT in µs.
pub fn net_ping(net: u64, address: u32, timeout_ms: u64) -> i64 {
    // SAFETY: the kernel validates the handle.
    unsafe {
        syscall(
            Syscall::NetPing.number(),
            [net, u64::from(address), timeout_ms, 0, 0, 0],
        ) as i64
    }
}

/// Resolve a DNS name, returning the address as a big-endian integer.
pub fn net_resolve(net: u64, name: &str) -> i64 {
    // SAFETY: the kernel validates the handle and pointer.
    unsafe {
        syscall(
            Syscall::NetResolve.number(),
            [net, name.as_ptr() as u64, name.len() as u64, 0, 0, 0],
        ) as i64
    }
}

/// Acquire the tracing capability (PID 1 only).
pub fn trace_acquire() -> i64 {
    // SAFETY: the syscall is safe to issue.
    unsafe { syscall(Syscall::TraceAcquire.number(), [0; 6]) as i64 }
}

/// Enable tracing through the trace capability.
pub fn trace_on(trace: u64) -> i64 {
    // SAFETY: the kernel validates the handle.
    unsafe {
        syscall(
            Syscall::TraceCtl.number(),
            [trace, centaur_abi::TRACE_OP_ON as u64, 0, 0, 0, 0],
        ) as i64
    }
}

/// Disable tracing through the trace capability.
pub fn trace_off(trace: u64) -> i64 {
    // SAFETY: the kernel validates the handle.
    unsafe {
        syscall(
            Syscall::TraceCtl.number(),
            [trace, centaur_abi::TRACE_OP_OFF as u64, 0, 0, 0, 0],
        ) as i64
    }
}

/// Disable tracing and discard every record.
pub fn trace_clear(trace: u64) -> i64 {
    // SAFETY: the kernel validates the handle.
    unsafe {
        syscall(
            Syscall::TraceCtl.number(),
            [trace, centaur_abi::TRACE_OP_CLEAR as u64, 0, 0, 0, 0],
        ) as i64
    }
}

/// Read trace metadata.
pub fn trace_info(trace: u64, info: &mut centaur_abi::TraceInfo) -> i64 {
    // SAFETY: the kernel validates the handle and pointer.
    unsafe {
        syscall(
            Syscall::TraceCtl.number(),
            [
                trace,
                centaur_abi::TRACE_OP_INFO as u64,
                info as *mut centaur_abi::TraceInfo as u64,
                core::mem::size_of::<centaur_abi::TraceInfo>() as u64,
                0,
                0,
            ],
        ) as i64
    }
}

/// Copy the surviving trace records into `events`; returns the record count.
pub fn trace_dump(trace: u64, events: &mut [centaur_abi::TraceEvent]) -> i64 {
    let length = core::mem::size_of_val(events) as u64;
    // SAFETY: the kernel validates the handle and pointer and never writes
    // beyond the supplied length.
    unsafe {
        syscall(
            Syscall::TraceCtl.number(),
            [
                trace,
                centaur_abi::TRACE_OP_DUMP as u64,
                events.as_mut_ptr() as u64,
                length,
                0,
                0,
            ],
        ) as i64
    }
}

/// Copy the kernel event-name table into `names`; returns the total entry
/// count (which may exceed `names.len()`).
pub fn trace_names(trace: u64, names: &mut [centaur_abi::TraceName]) -> i64 {
    let length = core::mem::size_of_val(names) as u64;
    // SAFETY: the kernel validates the handle and pointer and never writes
    // beyond the supplied length.
    unsafe {
        syscall(
            Syscall::TraceCtl.number(),
            [
                trace,
                centaur_abi::TRACE_OP_NAMES as u64,
                names.as_mut_ptr() as u64,
                length,
                0,
                0,
            ],
        ) as i64
    }
}

/// Read the previous boot's crash record into `buffer`.
pub fn crash_read(trace: u64, buffer: &mut [u8]) -> i64 {
    // SAFETY: the kernel validates the handle and pointer.
    unsafe {
        syscall(
            Syscall::CrashRead.number(),
            [
                trace,
                buffer.as_mut_ptr() as u64,
                buffer.len() as u64,
                0,
                0,
                0,
            ],
        ) as i64
    }
}
