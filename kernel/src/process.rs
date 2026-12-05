//! Process model and the ELF program loader.
//!
//! A [`Process`] owns its user [`AddressSpace`] and is stored in a boxed
//! registry so its address stays stable while [`Thread`](crate::thread::Thread)
//! objects hold raw pointers to it. The loader parses an ELF image with
//! [`centaur_elf`], maps each `PT_LOAD` segment with its exact permissions, and
//! builds a guard-paged user stack at a randomized base containing `argc`,
//! `argv`, and a small auxiliary vector. A user process's main thread enters
//! ring 3 through the `user_entry` trampoline in `crate::thread`.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};

use centaur_abi::{CapTransfer, Error, SpawnInfo};
use centaur_cap::{Handle, HandleTable, Rights};
use centaur_elf::{Elf, Segment};
use centaur_lock::IrqSpinLock;
use centaur_log::info;
#[cfg(feature = "selftest")]
use centaur_log::warn;
use centaur_mm::paging::Permissions;
use centaur_mm::{PhysAddr, VirtAddr, PAGE_SIZE, USER_SPACE_END};
use centaur_sched::{Class, CpuSet};

use crate::kobject::KernelObject;
use crate::limits;
use crate::mm::address_space::AddressSpace;
use crate::mm::{frame, stack};
use crate::sync::WaitQueue;
use crate::thread::Thread;
use crate::{percpu, rand, sched, smp, thread};

/// Auxiliary vector tag: end of the vector.
const AT_NULL: u64 = 0;
/// Auxiliary vector tag: system page size.
const AT_PAGESZ: u64 = 6;
/// Auxiliary vector tag: process entry point.
const AT_ENTRY: u64 = 9;

/// Size of a user stack, in bytes (a guard page sits below it, unmapped).
const USER_STACK_SIZE: u64 = 64 * 1024;
/// Number of pages in the user stack.
const USER_STACK_PAGES: u64 = USER_STACK_SIZE / PAGE_SIZE;

/// The window (in bytes) over which the stack base is randomized, just below
/// the top of the user address space.
const STACK_RANDOM_WINDOW: u64 = 1 << 30;
/// Exclusive upper bound for the randomized stack top.
const STACK_TOP_MAX: u64 = USER_SPACE_END - 1;

/// Encoded running state in the atomic state word.
const STATE_RUNNING: u8 = 0;
/// Encoded zombie state in the atomic state word.
const STATE_ZOMBIE: u8 = 1;
/// Sentinel in `exit_status` meaning "still running".
const EXIT_NONE: i32 = i32::MIN;

/// A running (or runnable) user process.
pub struct Process {
    /// Stable identifier, unique for the lifetime of the kernel.
    pub pid: u64,
    /// Human-readable program name (from the spawn request).
    pub name: String,
    /// The process's user address space.
    pub address_space: AddressSpace,
    /// Ids of the process's threads, protected by `threads_lock`.
    pub threads: Vec<u64>,
    /// Exit status, or [`EXIT_NONE`] while the process runs.
    pub exit_status: AtomicI32,
    /// The process's capability handle table, protected by `handles_lock`.
    pub handles: HandleTable<KernelObject>,
    /// Serialises handle-table access from threads on different CPUs.
    pub handles_lock: IrqSpinLock<()>,
    /// Serialises the thread-id list and the live-thread count transition.
    pub threads_lock: IrqSpinLock<()>,
    /// Number of threads that have not exited yet.
    pub live_threads: AtomicU32,
    /// Set by `kill`; checked before every return to ring 3.
    pub kill_pending: AtomicBool,
    /// Parent process pid, or `None` for the root process.
    pub parent: Option<u64>,
    /// Lifecycle state.
    pub state: AtomicU8,
    /// Woken when the process exits, so a waiting parent can reap it.
    pub exited: WaitQueue,
}

impl Drop for Process {
    fn drop(&mut self) {
        // Close every socket exactly once while the handle table still owns the
        // Arc; the global socket table otherwise keeps a killed process's
        // connections alive forever.
        for object in self.handles.values() {
            if let KernelObject::Socket(entry) = object {
                crate::socket::shutdown_entry(entry);
            }
        }
        // Cancel every pending ring operation before the address space goes
        // away: the operations hold pinned pages in it.
        let rings: Vec<alloc::sync::Arc<crate::ring::Ring>> = self
            .handles
            .values()
            .filter_map(|object| match object {
                KernelObject::Ring(ring) => Some(alloc::sync::Arc::clone(ring)),
                _ => None,
            })
            .collect();
        for ring in rings {
            crate::ring::shutdown(&ring);
        }
        // Dropping the handle table releases VMOs, channels, files, and rings.
        // The address space is torn down last: its VMO pins and page tables
        // reference the same frames.
        let mapped = self.address_space.mapped_bytes();
        self.address_space.teardown();
        info!(
            target: "process",
            "process {} torn down ({} handles, {} live threads, {} mapped bytes)",
            self.pid,
            self.handles.len(),
            self.live_threads.load(Ordering::Acquire),
            mapped,
        );
    }
}

// SAFETY: a `Process` is boxed (via `Arc`) in the registry with a stable
// address, and its fields are accessed under the registry lock or by the owning
// thread. The handle table and address space are themselves `Send`/`Sync`.
unsafe impl Send for Process {}
// SAFETY: see the `Send` impl above; the registry lock serialises access.
unsafe impl Sync for Process {}

/// The result of loading an executable into a fresh address space.
pub struct LoadedImage {
    /// The populated address space.
    pub space: AddressSpace,
    /// User entry point.
    pub entry: u64,
    /// Initial user stack pointer (`argc` address).
    pub user_rsp: u64,
}

/// Why loading an image failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoadError {
    /// A segment address range was invalid.
    BadSegment,
    /// A physical frame could not be allocated.
    OutOfMemory,
    /// A mapping or VMA operation failed.
    MapFailed,
}

/// The process registry. Boxed so a process never moves while threads point at
/// it (a plain `Vec` realloc would invalidate those raw pointers).
/// The process registry. Each process is `Arc`-shared so its address stays
/// stable for raw thread pointers and so handles can share ownership.
static PROCESSES: IrqSpinLock<Vec<Arc<Process>>> = IrqSpinLock::new(Vec::new());
/// Next pid to hand out.
static NEXT_PID: AtomicU64 = AtomicU64::new(1);

/// Load an ELF image into a fresh address space with a prepared user stack.
///
/// Does not register or spawn anything; it only parses, maps, and lays out the
/// stack. Used by the self-test and by [`spawn_from_elf`].
pub fn load(bytes: &[u8], args: &[&[u8]], env: &[&[u8]]) -> Option<LoadedImage> {
    let elf = Elf::parse(bytes).ok()?;
    let space = AddressSpace::new_user()?;
    map_segments(&space, bytes, &elf).ok()?;
    let stack_top = random_stack_top();
    let user_rsp = build_user_stack(&space, stack_top, args, env, elf.entry())?;
    Some(LoadedImage {
        space,
        entry: elf.entry(),
        user_rsp,
    })
}

/// Load `bytes` and spawn it as a new process. Returns the new pid, or `None`
/// when loading or spawning fails.
#[allow(dead_code)] // the no-capability spawn path, kept for future exec/spawn callers
pub fn spawn_from_elf(bytes: &[u8], name: &str, args: &[&[u8]]) -> Option<u64> {
    spawn_from_elf_with_caps(bytes, name, args, &[], &[])
}

/// Load `bytes` and spawn it with an initial capability set and environment.
///
/// The capabilities are inserted in order, so PID 1's first capability is its
/// bootstrap root (handle index 0, generation 0) when the kernel supplies one.
pub fn spawn_from_elf_with_caps(
    bytes: &[u8],
    name: &str,
    args: &[&[u8]],
    env: &[&[u8]],
    caps: &[(KernelObject, Rights)],
) -> Option<u64> {
    let image = load(bytes, args, env)?;

    let mut handles = HandleTable::new();
    for (object, rights) in caps {
        if handles.len() >= limits::MAX_HANDLES_PER_PROCESS {
            return None;
        }
        handles.insert(object.clone(), *rights);
    }

    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let process = Arc::new(Process {
        pid,
        name: String::from(name),
        address_space: image.space,
        threads: Vec::new(),
        exit_status: AtomicI32::new(EXIT_NONE),
        handles,
        handles_lock: IrqSpinLock::new(()),
        threads_lock: IrqSpinLock::new(()),
        live_threads: AtomicU32::new(1),
        kill_pending: AtomicBool::new(false),
        parent: None,
        state: AtomicU8::new(STATE_RUNNING),
        exited: WaitQueue::new(),
    });
    let pointer = Arc::as_ptr(&process).cast_mut();
    PROCESSES.lock().push(process);

    let kernel_stack = stack::alloc(sched::THREAD_STACK_SIZE)?;
    let boxed = Arc::new(thread::Thread::new_user(
        0,
        String::from(name),
        kernel_stack,
        pointer,
        image.entry,
        image.user_rsp,
        Class::Normal,
    ));
    // Keep the new thread from running before its process is fully registered.
    let _guard = percpu::preempt_disable();
    let thread_id = sched::insert_thread(boxed)?;
    // SAFETY: `pointer` refers to the process box stored in `PROCESSES` above.
    unsafe {
        let _guard = (*pointer).threads_lock.lock();
        (*pointer).threads.push(thread_id);
    }

    info!(
        target: "process",
        "spawned process {} '{}' entry={:#x} rsp={:#x}",
        pid,
        name,
        image.entry,
        image.user_rsp
    );
    Some(pid)
}

/// Record `status` for the current process and terminate the current thread.
///
/// A kernel thread (no owning process) simply exits. For a user process this
/// records the exit status, marks it a zombie, reparents its children to init,
/// and wakes any waiting parent.
pub fn exit_current(status: i32) -> ! {
    let current = thread::current();
    if !current.is_null() {
        // SAFETY: `current` is a live thread owned by the scheduler.
        let process = unsafe { (*current).process };
        if !process.is_null() {
            // A process-wide exit terminates every thread, not just the caller.
            terminate_process(process, status);
        }
    }
    sched::exit_current()
}

/// Signal number reported when a user process is force-killed.
pub const SIGKILL: i32 = 9;
/// Signal number reported when a user process hits an unrecoverable fault.
pub const SIGSEGV: i32 = 11;

/// Mark a process a zombie, wake its threads, and interrupt blocked waits.
///
/// Idempotent: the first caller wins the exit status. Every thread is left
/// interrupted so a blocking syscall returns `EINTR` and the return-to-user
/// check terminates it before it can run user code again.
pub fn terminate_process(process: *mut Process, status: i32) {
    if process.is_null() {
        return;
    }
    // SAFETY: `process` is a live registry entry.
    let process_ref = unsafe { &*process };
    if process_ref
        .state
        .compare_exchange(
            STATE_RUNNING,
            STATE_ZOMBIE,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
    {
        process_ref.exit_status.store(status, Ordering::Release);
        reparent_children(process_ref.pid);
        info!(
            target: "process",
            "process {} exited with status {status}",
            process_ref.pid
        );
    }
    process_ref.kill_pending.store(true, Ordering::Release);
    process_ref.exited.wake_all();

    let ids = {
        let _guard = process_ref.threads_lock.lock();
        process_ref.threads.clone()
    };
    for id in ids {
        let Some(thread) = sched::lookup(id) else {
            continue;
        };
        // SAFETY: the id table publishes live threads.
        unsafe {
            (*thread).interrupt();
            if (*thread).state() == thread::ThreadState::Running {
                // Wake every CPU: `last_cpu` can be stale after a migration and
                // a spinner must take a trap to observe the kill flag.
                for cpu in 0..percpu::MAX_CPUS as u32 {
                    if smp::online_bit(cpu) {
                        smp::resched_cpu(cpu);
                    }
                }
            }
        }
        if sched::retire_off_cpu(id) {
            continue;
        }
        sched::wake(id);
        sched::force_wake(id);
    }
}

/// Called by the scheduler after a dead thread's final switch.
///
/// The thread object can still be referenced by the registry at this point, but
/// its kernel stack and address space are no longer in use. This is the only
/// place the per-process live count is decremented, so `wait` cannot reap a
/// process while a thread is still running on its `CR3`.
pub fn on_thread_retired(thread: *mut Thread) {
    if thread.is_null() {
        return;
    }
    // SAFETY: the scheduler passes a live thread object.
    let process = unsafe { (*thread).process };
    // SAFETY: the scheduler passes a live thread object.
    if process.is_null() || unsafe { (*thread).exit_accounted.swap(true, Ordering::AcqRel) } {
        return;
    }
    // SAFETY: the scheduler passes a live thread object.
    let id = unsafe { (*thread).id };
    crate::futex::remove_thread(id);
    let remaining = {
        // SAFETY: `process` is kept alive by the registry until every thread
        // has retired and the parent reaps it.
        let process_ref = unsafe { &*process };
        {
            let _guard = process_ref.threads_lock.lock();
            // SAFETY: the lock serialises the list; the process is live.
            unsafe { (*process).threads.retain(|queued| *queued != id) };
        }
        process_ref.live_threads.fetch_sub(1, Ordering::AcqRel) - 1
    };
    if remaining == 0 {
        // A zombie must not keep a pipe write end open, or a parent blocked in
        // a pipe read could never observe EOF and never reach `wait`. Release
        // pipe ends here, before the process is reaped. Other object kinds keep
        // their existing reap-time lifetime.
        release_pipe_ends(process);
        // SAFETY: `process` is still a live registry entry.
        let process_ref = unsafe { &*process };
        if process_ref
            .state
            .compare_exchange(
                STATE_RUNNING,
                STATE_ZOMBIE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            process_ref.exit_status.store(0, Ordering::Release);
            reparent_children(process_ref.pid);
        }
        process_ref.exited.wake_all();
    }
}

/// Drop this process's pipe ends now that no thread can use them.
///
/// The table is drained under its lock, but the objects (and their 64 KiB
/// rings) are dropped after the lock is released.
fn release_pipe_ends(process: *mut Process) {
    if process.is_null() {
        return;
    }
    let drained = {
        // SAFETY: the caller guarantees `process` is a live registry entry and
        // all threads have retired, so no other user of its handle table runs.
        let process_ref = unsafe { &mut *process };
        let _guard = process_ref.handles_lock.lock();
        process_ref
            .handles
            .drain_where(|object| matches!(object, KernelObject::Pipe(_)))
    };
    drop(drained);
}

/// Whether the current process has a pending kill.
pub fn kill_pending() -> bool {
    let process = current_process();
    if process.is_null() {
        return false;
    }
    // SAFETY: `process` is the live process of the running thread.
    unsafe { (*process).kill_pending.load(Ordering::Acquire) }
}

/// Return the exit status of a zombie process without reaping it.
#[allow(dead_code)] // called by the qtest-negative kernel build
pub fn exit_status_of(pid: u64) -> Option<i32> {
    let registry = PROCESSES.lock();
    // Look the process up by pid first: filtering after selecting the first
    // zombie in the registry returns `None` whenever an earlier zombie exists.
    registry
        .iter()
        .find(|process| process.pid == pid)
        .filter(|process| {
            process.state.load(Ordering::Acquire) == STATE_ZOMBIE
                && process.exit_status.load(Ordering::Acquire) != EXIT_NONE
        })
        .map(|process| process.exit_status.load(Ordering::Acquire))
}

/// Reparent every child of `pid` to init (pid 1).
fn reparent_children(pid: u64) {
    let registry = PROCESSES.lock();
    for process in registry.iter() {
        let pointer = Arc::as_ptr(process).cast_mut();
        // SAFETY: the registry lock is held, and each process's address is
        // stable (the `Arc` lives in the registry).
        unsafe {
            if (*pointer).parent == Some(pid) {
                (*pointer).parent = Some(1);
            }
        }
    }
}

/// Whether `pid` exists and has become a zombie.
pub fn is_zombie(pid: u64) -> bool {
    let process = find_process(pid);
    if process.is_null() {
        return true;
    }
    // SAFETY: `find_process` returns a live registry entry.
    unsafe { (*process).state.load(Ordering::Acquire) == STATE_ZOMBIE }
}

/// Reserve PID 1 for the init process.
///
/// The kernel self-tests run before userland starts and may allocate and reap
/// their own process ids. Once they are finished and the registry is empty, the
/// boot handoff resets the counter so PID 1 is genuinely init.
pub fn reset_next_pid() {
    NEXT_PID.store(1, Ordering::Relaxed);
}

/// Return the current number of registered processes.
pub fn process_count() -> u64 {
    PROCESSES.lock().len() as u64
}

/// Return `(pid, state, name)` for the process at `index`, or `None`.
///
/// The registry lock is released before the caller touches user memory.
pub fn snapshot_entry(index: usize) -> Option<(u64, u32, String)> {
    let registry = PROCESSES.lock();
    let process = registry.get(index)?;
    let state = if process.state.load(Ordering::Acquire) == STATE_ZOMBIE {
        centaur_abi::PROCESS_STATE_ZOMBIE
    } else {
        centaur_abi::PROCESS_STATE_RUNNING
    };
    Some((process.pid, state, process.name.clone()))
}

/// Clone the `Arc` for the current thread's process.
///
/// Kernel threads have no process and return `None`. The clone keeps the address
/// space (and every page pinned by an asynchronous operation) alive after the
/// submitting syscall returns.
pub fn clone_current_process() -> Option<Arc<Process>> {
    let process = current_process();
    if process.is_null() {
        return None;
    }
    // SAFETY: `process` is the live process of the running thread and is held by
    // the registry; the pid is immutable.
    let pid = unsafe { (*process).pid };
    let registry = PROCESSES.lock();
    registry
        .iter()
        .find(|candidate| candidate.pid == pid)
        .cloned()
}

/// Return the current thread's process, or null for a kernel thread.
pub fn current_process() -> *mut Process {
    let current = thread::current();
    if current.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `current` is a live thread owned by the scheduler.
    unsafe { (*current).process }
}

/// Resolve a user page fault in the current thread's process.
///
/// Returns `true` when the fault was a demand-zero page and has been mapped.
pub fn handle_current_fault(address: u64, write: bool) -> bool {
    let process = current_process();
    if process.is_null() {
        return false;
    }
    // SAFETY: `process` is the live process of the running thread. Its address
    // space owns the lock that serialises this fault against other threads.
    unsafe { (*process).address_space.handle_fault(address, write) }
}

/// Find a process by pid, or null.
pub fn find_process(pid: u64) -> *mut Process {
    let registry = PROCESSES.lock();
    registry
        .iter()
        .find(|process| process.pid == pid)
        .map(|process| Arc::as_ptr(process).cast_mut())
        .unwrap_or(core::ptr::null_mut())
}

/// Remove and return a process from the registry.
fn reap(pid: u64) -> Option<Arc<Process>> {
    let mut registry = PROCESSES.lock();
    let index = registry.iter().position(|process| process.pid == pid)?;
    Some(registry.remove(index))
}

/// Resolve a handle in `process`'s table and check it grants `required`.
fn resolve_handle(
    process: *mut Process,
    handle_raw: u64,
    required: Rights,
) -> Result<KernelObject, Error> {
    let handle = Handle::from_raw(handle_raw);
    // SAFETY: `process` is live and resolve_handle_locked serialises the table.
    let (object, rights) = unsafe { resolve_handle_locked(process, handle) }?;
    if !rights.contains(required) {
        return Err(Error::Ecapdenied);
    }
    Ok(object)
}

/// Insert a handle, enforcing the per-process limit and serialising the table.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn insert_handle(
    process: *mut Process,
    object: KernelObject,
    rights: Rights,
) -> Result<Handle, Error> {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &mut *process };
    let _guard = process_ref.handles_lock.lock();
    if process_ref.handles.len() >= limits::MAX_HANDLES_PER_PROCESS {
        return Err(Error::Enomem);
    }
    Ok(process_ref.handles.insert(object, rights))
}

/// Duplicate a handle under the table lock, enforcing the handle limit.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn dup_handle(
    process: *mut Process,
    handle: Handle,
    rights_mask: Rights,
) -> Result<Handle, Error> {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &mut *process };
    let _guard = process_ref.handles_lock.lock();
    if process_ref.handles.len() >= limits::MAX_HANDLES_PER_PROCESS {
        return Err(Error::Enomem);
    }
    process_ref
        .handles
        .dup(handle, rights_mask)
        .map_err(|error| match error {
            centaur_cap::CapError::BadHandle => Error::Ebadf,
            centaur_cap::CapError::MissingRight => Error::Ecapdenied,
        })
}

/// Resolve a handle while holding the process handle-table lock.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn resolve_handle_locked(
    process: *mut Process,
    handle: Handle,
) -> Result<(KernelObject, Rights), Error> {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &*process };
    let _guard = process_ref.handles_lock.lock();
    let object = process_ref.handles.get(handle).ok_or(Error::Ebadf)?.clone();
    let rights = process_ref.handles.rights(handle).ok_or(Error::Ebadf)?;
    Ok((object, rights))
}

/// Drop a handle while holding the process handle-table lock.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn drop_handle_locked(process: *mut Process, handle: Handle) -> bool {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &mut *process };
    let _guard = process_ref.handles_lock.lock();
    process_ref.handles.drop(handle)
}

/// Resolve a handle together with its delegation token.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn resolve_handle_with_token(
    process: *mut Process,
    handle: Handle,
) -> Result<(KernelObject, Rights, centaur_cap::CapToken), Error> {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &*process };
    let _guard = process_ref.handles_lock.lock();
    let object = process_ref.handles.get(handle).ok_or(Error::Ebadf)?.clone();
    let rights = process_ref.handles.rights(handle).ok_or(Error::Ebadf)?;
    let token = process_ref.handles.token(handle).ok_or(Error::Ebadf)?;
    Ok((object, rights, token))
}

/// Revoke a handle and its delegation subtree.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn revoke_handle(process: *mut Process, handle: Handle) -> Result<(), Error> {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &mut *process };
    let _guard = process_ref.handles_lock.lock();
    process_ref.handles.revoke(handle).map_err(|_| Error::Ebadf)
}

/// Detach a handle for a transfer, keeping its delegation token.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn detach_handle(
    process: *mut Process,
    handle: Handle,
    required: Rights,
    mask: Rights,
) -> Result<(KernelObject, Rights, centaur_cap::CapToken), Error> {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &mut *process };
    let _guard = process_ref.handles_lock.lock();
    process_ref
        .handles
        .detach_checked(handle, required, mask)
        .map_err(|error| match error {
            centaur_cap::CapError::BadHandle => Error::Ebadf,
            centaur_cap::CapError::MissingRight => Error::Ecapdenied,
        })
}

/// Insert a capability delegated from `parent`.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn insert_child_handle(
    process: *mut Process,
    object: KernelObject,
    rights: Rights,
    parent: &centaur_cap::CapToken,
) -> Result<Handle, Error> {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &mut *process };
    let _guard = process_ref.handles_lock.lock();
    if process_ref.handles.len() >= limits::MAX_HANDLES_PER_PROCESS {
        return Err(Error::Enomem);
    }
    Ok(process_ref.handles.insert_child(object, rights, parent))
}

/// Number of live handles.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn handle_count(process: *mut Process) -> usize {
    // SAFETY: forwarded from the caller.
    // SAFETY: forwarded from the caller; the guard is dropped at the end.
    unsafe {
        let process_ref = &*process;
        let _guard = process_ref.handles_lock.lock();
        process_ref.handles.len()
    }
}

/// Number of handles of one kernel-object kind.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn count_handles_of_kind(process: *mut Process, kind: u32) -> usize {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &*process };
    let _guard = process_ref.handles_lock.lock();
    process_ref
        .handles
        .values()
        .filter(|object| object.kind() == kind)
        .count()
}

/// Bytes of VMO-backed storage referenced by the handle table.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn accounted_vmo_bytes(process: *mut Process) -> u64 {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &*process };
    let _guard = process_ref.handles_lock.lock();
    process_ref
        .handles
        .values()
        .filter(|object| matches!(object, KernelObject::Vmo(_) | KernelObject::Ring(_)))
        .map(KernelObject::accounted_bytes)
        .sum()
}

/// Bytes of pipe-ring storage referenced by the handle table.
///
/// # Safety
///
/// `process` must be a live process.
pub unsafe fn accounted_pipe_bytes(process: *mut Process) -> u64 {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &*process };
    let _guard = process_ref.handles_lock.lock();
    process_ref
        .handles
        .values()
        .filter(|object| matches!(object, KernelObject::Pipe(_)))
        .map(KernelObject::accounted_bytes)
        .sum()
}

/// Reserve a thread slot and publish `id` in the process's thread list.
///
/// # Safety
///
/// `process` must be a live process and `id` must name a thread that has just
/// been inserted into the scheduler.
pub unsafe fn add_thread(process: *mut Process, id: u64) -> Result<(), Error> {
    // SAFETY: forwarded from the caller.
    let process_ref = unsafe { &*process };
    let _guard = process_ref.threads_lock.lock();
    if process_ref.live_threads.load(Ordering::Acquire) as usize >= limits::MAX_THREADS_PER_PROCESS
    {
        return Err(Error::Enomem);
    }
    // SAFETY: the lock serialises the Vec; the caller owns publication.
    unsafe { (*process).threads.push(id) };
    process_ref.live_threads.fetch_add(1, Ordering::AcqRel);
    Ok(())
}

/// The process id of the current process (0 for a kernel thread).
pub fn getpid() -> u64 {
    let process = current_process();
    if process.is_null() {
        0
    } else {
        // SAFETY: `process` is live.
        unsafe { (*process).pid }
    }
}

/// `proc_spawn`: load a VMO as a child of `parent`, transferring only the listed
/// capabilities (each attenuated), with an argument and environment vector.
/// Returns the child pid and, when requested, a process handle in the parent.
pub fn proc_spawn(
    parent: *mut Process,
    vmo_handle: u64,
    info_ptr: u64,
    info_len: u64,
) -> Result<u64, Error> {
    let parent = non_null_process(parent)?;
    if info_len != size_of::<SpawnInfo>() as u64 {
        return Err(Error::Einval);
    }
    let mut info = SpawnInfo::default();
    // SAFETY: `SpawnInfo` is `repr(C)` with no padding, so its byte view covers
    // the whole initialised object.
    let info_bytes = unsafe {
        core::slice::from_raw_parts_mut(
            (&mut info as *mut SpawnInfo).cast::<u8>(),
            size_of::<SpawnInfo>(),
        )
    };
    crate::mm::usercopy::copy_from_user(info_bytes, info_ptr).map_err(|_| Error::Efault)?;

    let object = resolve_handle(parent, vmo_handle, Rights::READ)?;
    let vmo = match &object {
        KernelObject::Vmo(vmo) => vmo,
        _ => return Err(Error::Eperm),
    };

    // Copy the capability-transfer list from the parent's user memory.
    let count = usize::try_from(info.caps_len).map_err(|_| Error::Einval)?;
    let mut caps = alloc::vec![CapTransfer::default(); count];
    if count > 0 {
        let byte_len = count
            .checked_mul(size_of::<CapTransfer>())
            .ok_or(Error::Einval)?;
        // SAFETY: `caps` is a `Vec<CapTransfer>`, so its pointer is aligned and
        // the byte slice covers the whole allocation.
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(caps.as_mut_ptr() as *mut u8, byte_len) };
        crate::mm::usercopy::copy_from_user(bytes, info.caps).map_err(|_| Error::Efault)?;
    }

    let args_bytes = copy_string_vector(info.args, info.args_len)?;
    let env_bytes = copy_string_vector(info.env, info.env_len)?;
    let args = split_nul(&args_bytes);
    let env = split_nul(&env_bytes);

    // Every non-PID-1 spawn needs a Spawn capability. PID 1 is the launcher
    // and bypasses the check so it can start the first services.
    // SAFETY: `parent` is the live caller.
    if unsafe { (*parent).pid } != 1 {
        if info.spawn_cap == 0 {
            return Err(Error::Ecapdenied);
        }
        let object = resolve_handle(parent, info.spawn_cap, Rights::READ)?;
        let KernelObject::Spawn(cap) = object else {
            return Err(Error::Ecapdenied);
        };
        let program = if info.program_len != 0 {
            copy_spawn_text(info.program, info.program_len)?
        } else {
            args.first()
                .and_then(|arg| core::str::from_utf8(arg).ok())
                .unwrap_or("")
                .into()
        };
        if !cap.allows(&program) {
            return Err(Error::Ecapdenied);
        }
    }

    let name = args
        .first()
        .and_then(|arg| core::str::from_utf8(arg).ok())
        .unwrap_or("child");
    let bytes = vmo.read_all();
    let (pid, handle) = spawn_child(parent, &bytes, name, &caps, &args, &env)?;
    if info.out_handle != 0 {
        let raw = handle.to_raw().to_le_bytes();
        crate::mm::usercopy::copy_to_user(info.out_handle, &raw).map_err(|_| Error::Efault)?;
    }
    Ok(pid)
}

/// Copy the program path used for a spawn-capability check.
fn copy_spawn_text(pointer: u64, length: u64) -> Result<String, Error> {
    let length = usize::try_from(length).map_err(|_| Error::Einval)?;
    if length == 0 || length > centaur_vfs::PATH_MAX {
        return Err(Error::Einval);
    }
    let mut bytes = alloc::vec![0u8; length];
    crate::mm::usercopy::copy_from_user(&mut bytes, pointer).map_err(|_| Error::Efault)?;
    let text = core::str::from_utf8(&bytes).map_err(|_| Error::Einval)?;
    if text.as_bytes().contains(&0) {
        return Err(Error::Einval);
    }
    Ok(String::from(text))
}

/// Copy a NUL-separated user string vector of at most [`centaur_abi::SPAWN_MAX_BYTES`].
fn copy_string_vector(pointer: u64, length: u64) -> Result<Vec<u8>, Error> {
    if length == 0 {
        return Ok(Vec::new());
    }
    if length > centaur_abi::SPAWN_MAX_BYTES {
        return Err(Error::Einval);
    }
    let mut bytes = alloc::vec![0u8; length as usize];
    crate::mm::usercopy::copy_from_user(&mut bytes, pointer).map_err(|_| Error::Efault)?;
    Ok(bytes)
}

/// Split a NUL-separated string vector into borrowed slices.
///
/// A trailing NUL is optional; empty entries are ignored.
fn split_nul(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    for field in bytes.split(|byte| *byte == 0) {
        if !field.is_empty() {
            out.push(field);
        }
    }
    out
}

/// Create and register a child process, transferring only `initial_caps`
/// (each attenuated). Returns the child, its entry point, and its user stack
/// pointer, but does not spawn its main thread (used by the self-test).
fn create_child(
    parent: *mut Process,
    bytes: &[u8],
    name: &str,
    initial_caps: &[CapTransfer],
    args: &[&[u8]],
    env: &[&[u8]],
) -> Result<(Arc<Process>, u64, u64), Error> {
    let image = load(bytes, args, env).ok_or(Error::Enoexec)?;
    let entry = image.entry;
    let user_rsp = image.user_rsp;

    let parent_pid = if parent.is_null() {
        None
    } else {
        // SAFETY: `parent` is live.
        Some(unsafe { (*parent).pid })
    };
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let child = Arc::new(Process {
        pid,
        name: String::from(name),
        address_space: image.space,
        threads: Vec::new(),
        exit_status: AtomicI32::new(EXIT_NONE),
        handles: HandleTable::new(),
        handles_lock: IrqSpinLock::new(()),
        threads_lock: IrqSpinLock::new(()),
        live_threads: AtomicU32::new(0),
        kill_pending: AtomicBool::new(false),
        parent: parent_pid,
        state: AtomicU8::new(STATE_RUNNING),
        exited: WaitQueue::new(),
    });
    let child_ptr = Arc::as_ptr(&child).cast_mut();

    // Transfer only the listed capabilities, each attenuated. Nothing else is
    // granted (no ambient authority).
    if !parent.is_null() {
        for transfer in initial_caps {
            let handle = Handle::from_raw(transfer.handle);
            let mask = Rights::from_bits_retain(transfer.rights as u32);
            // SAFETY: `parent` is live; the helper locks its table.
            let (object, rights, token) = unsafe { resolve_handle_with_token(parent, handle) }?;
            let attenuated = rights & mask;
            // SAFETY: `child_ptr` is the process being constructed. The child
            // token is delegated from the parent's token, so revoking the
            // parent invalidates the child's copy too.
            unsafe {
                if (*child_ptr).handles.len() >= limits::MAX_HANDLES_PER_PROCESS {
                    return Err(Error::Enomem);
                }
                (*child_ptr)
                    .handles
                    .insert_child(object, attenuated, &token)
            };
        }
    }

    PROCESSES.lock().push(Arc::clone(&child));
    Ok((child, entry, user_rsp))
}

/// Load `bytes` as a child of `parent`, transferring only `initial_caps`.
///
/// Returns the child pid and a process-capability handle in the parent's table
/// so the parent can `wait`/`kill` it.
fn spawn_child(
    parent: *mut Process,
    bytes: &[u8],
    name: &str,
    initial_caps: &[CapTransfer],
    args: &[&[u8]],
    env: &[&[u8]],
) -> Result<(u64, Handle), Error> {
    let (child, entry, user_rsp) = create_child(parent, bytes, name, initial_caps, args, env)?;
    let pid = child.pid;
    // Check the thread limit before allocating the kernel stack or publishing
    // the thread. `add_thread` re-checks under the process lock.
    // SAFETY: `child` is live.
    if unsafe {
        (*Arc::as_ptr(&child).cast_mut())
            .live_threads
            .load(Ordering::Acquire)
    } as usize
        >= limits::MAX_THREADS_PER_PROCESS
    {
        return Err(Error::Enomem);
    }
    // Give the parent a handle to its child. This is how init waits for and
    // restarts services; the child does not inherit it.
    // SAFETY: `parent` is live and insert_handle serialises its table.
    let handle = unsafe {
        insert_handle(
            parent,
            KernelObject::Process(Arc::clone(&child)),
            Rights::WAIT | Rights::KILL,
        )?
    };
    let child_ptr = Arc::as_ptr(&child).cast_mut();
    let kernel_stack = stack::alloc(sched::THREAD_STACK_SIZE).ok_or(Error::Enomem)?;
    let new_thread = Arc::new(thread::Thread::new_user(
        0,
        String::from("child"),
        kernel_stack,
        child_ptr,
        entry,
        user_rsp,
        Class::Normal,
    ));
    let _guard = percpu::preempt_disable();
    let thread_id = sched::insert_thread(new_thread).ok_or(Error::Enomem)?;
    // SAFETY: `child_ptr` is the registered child process.
    unsafe { add_thread(child_ptr, thread_id)? };
    info!(target: "process", "spawned child process {pid}");
    Ok((pid, handle))
}

/// `wait`: block until the process referenced by `proc_handle` exits, then reap
/// it and return its exit status.
pub fn wait(parent: *mut Process, proc_handle: u64) -> Result<u64, Error> {
    let parent = non_null_process(parent)?;
    let object = resolve_handle(parent, proc_handle, Rights::WAIT)?;
    let child_pid = match &object {
        KernelObject::Process(process) => process.pid,
        _ => return Err(Error::Eperm),
    };

    loop {
        let child_ptr = find_process(child_pid);
        if child_ptr.is_null() {
            return Err(Error::Echild);
        }
        // SAFETY: `child_ptr` is a live process in the registry.
        let zombie = unsafe { (*child_ptr).state.load(Ordering::Acquire) == STATE_ZOMBIE };
        // SAFETY: `child_ptr` is a live process in the registry.
        let live = unsafe { (*child_ptr).live_threads.load(Ordering::Acquire) };
        if zombie && live == 0 {
            break;
        }
        // Poll at 1 ms rather than queueing on `exited`: the child may retire
        // between the check above and the queue insertion, and a plain
        // `WaitQueue::wait` cannot recheck the process predicate. A short poll
        // closes that lost-wakeup window on SMP.
        sched::sleep_ns(1_000_000);
    }

    let child = reap(child_pid).ok_or(Error::Echild)?;
    let status = child.exit_status.load(Ordering::Acquire);
    // The child is fully retired; the parent no longer needs its handle. Drop it
    // before returning so the process Arc (and its address space) can be torn
    // down even if the parent never calls cap_drop.
    // SAFETY: `parent` is live.
    unsafe { drop_handle_locked(parent, Handle::from_raw(proc_handle)) };
    drop(object);
    drop(child);
    Ok(if status == EXIT_NONE { 0 } else { status } as u64)
}

/// `kill`: terminate the process referenced by `proc_handle`, requiring the
/// `KILL` right.
pub fn kill(parent: *mut Process, proc_handle: u64) -> Result<u64, Error> {
    let parent = non_null_process(parent)?;
    let object = resolve_handle(parent, proc_handle, Rights::KILL)?;
    let target_pid = match &object {
        KernelObject::Process(process) => process.pid,
        _ => return Err(Error::Eperm),
    };
    let target = find_process(target_pid);
    if target.is_null() {
        return Err(Error::Echild);
    }
    terminate_process(target, -SIGKILL);
    info!(target: "process", "killed process {target_pid}");
    Ok(0)
}

/// `thread_create`: spawn a new thread in the current process at `entry_rip`.
///
/// `return_rip` becomes the initial return address on the new thread's stack,
/// so a thread entry that returns lands in a userland trampoline that calls
/// `thread_exit` instead of jumping to address zero (the old argc slot).
///
/// `affinity_mask == 0` allows every online CPU. A non-zero mask is intersected
/// with the online set and rejected when the intersection is empty, so userland
/// cannot create a thread that can never run.
pub fn thread_create(
    parent: *mut Process,
    entry_rip: u64,
    affinity_mask: u64,
    return_rip: u64,
) -> Result<u64, Error> {
    let parent = non_null_process(parent)?;
    // SAFETY: `parent` is live.
    if unsafe { (*parent).live_threads.load(Ordering::Acquire) } as usize
        >= limits::MAX_THREADS_PER_PROCESS
    {
        return Err(Error::Enomem);
    }
    let stack_top = random_stack_top();
    // SAFETY: `parent` is live and owns its address space; the space has its
    // own lock for concurrent threads.
    let user_rsp = unsafe { build_thread_stack(&(*parent).address_space, stack_top, return_rip) }
        .ok_or(Error::Enomem)?;
    let kernel_stack = stack::alloc(sched::THREAD_STACK_SIZE).ok_or(Error::Enomem)?;
    let new_thread = Arc::new(thread::Thread::new_user(
        0,
        String::from("thread"),
        kernel_stack,
        parent,
        entry_rip,
        user_rsp,
        Class::Normal,
    ));
    let online = CpuSet::from_mask(smp::online_mask());
    let requested = if affinity_mask == 0 {
        online
    } else {
        CpuSet::from_mask(affinity_mask).intersection(online)
    };
    if requested.is_empty() {
        return Err(Error::Einval);
    }
    // Threads created by userland may run on any online CPU unless the caller
    // asked for a specific mask. Process main threads stay on their spawning
    // CPU until the address-space handoff is fully validated.
    new_thread.set_affinity(requested);
    let _guard = percpu::preempt_disable();
    let thread_id = sched::insert_thread(new_thread).ok_or(Error::Enomem)?;
    // SAFETY: `parent` is live.
    unsafe { add_thread(parent, thread_id)? };
    Ok(thread_id)
}

/// Reject a null process pointer.
fn non_null_process(process: *mut Process) -> Result<*mut Process, Error> {
    if process.is_null() {
        Err(Error::Eperm)
    } else {
        Ok(process)
    }
}

/// Map every load segment with its exact permissions, copying file data in.
fn map_segments(space: &AddressSpace, bytes: &[u8], elf: &Elf) -> Result<(), LoadError> {
    for segment in elf.segments() {
        if segment.mem_size == 0 {
            continue;
        }
        let start = segment.vaddr & !(PAGE_SIZE - 1);
        let end = segment
            .vaddr
            .checked_add(segment.mem_size)
            .ok_or(LoadError::BadSegment)?;
        let end_aligned = end
            .checked_add(PAGE_SIZE - 1)
            .map(|e| e & !(PAGE_SIZE - 1))
            .ok_or(LoadError::BadSegment)?;
        let length = end_aligned
            .checked_sub(start)
            .ok_or(LoadError::BadSegment)?;
        let permissions = permissions_for(segment);
        let start_address = VirtAddr::try_new(start).ok_or(LoadError::BadSegment)?;
        space
            .map_anon(start_address, length, permissions)
            .map_err(|_| LoadError::MapFailed)?;

        for page in 0..length / PAGE_SIZE {
            let virtual_address =
                VirtAddr::try_new(start + page * PAGE_SIZE).ok_or(LoadError::BadSegment)?;
            let physical = frame::alloc_frame().ok_or(LoadError::OutOfMemory)?;
            copy_page(bytes, segment, page, physical);
            if space
                .map_user_frame(virtual_address, physical, permissions)
                .is_err()
            {
                let _ = frame::free_frame(physical);
                return Err(LoadError::MapFailed);
            }
        }
    }
    Ok(())
}

/// Choose the [`Permissions`] for a segment. The parser guarantees no segment is
/// both writable and executable, so this can never produce a W^X mapping.
fn permissions_for(segment: &Segment) -> Permissions {
    if segment.is_writable() {
        Permissions::user_read_write()
    } else if segment.is_executable() {
        Permissions::user_read_execute()
    } else {
        Permissions::user_read()
    }
}

/// Copy the file-backed bytes that belong to `page` into the physical frame.
fn copy_page(bytes: &[u8], segment: &Segment, page: u64, physical: PhysAddr) {
    let segment_start = segment.vaddr & !(PAGE_SIZE - 1);
    let page_vaddr = segment_start + page * PAGE_SIZE;
    let data_start = segment.vaddr.max(page_vaddr);
    let data_end = segment
        .vaddr
        .saturating_add(segment.file_size)
        .min(page_vaddr + PAGE_SIZE);
    if data_end <= data_start {
        return;
    }
    let count = (data_end - data_start) as usize;
    let file_offset = (segment.file_offset + (data_start - segment.vaddr)) as usize;
    let destination_offset = (data_start - page_vaddr) as usize;
    let Some(source) = bytes.get(file_offset..file_offset + count) else {
        return;
    };
    let Some(virtual_address) = frame::phys_to_virt(physical) else {
        return;
    };
    // SAFETY: `physical` is an exclusively owned frame reachable through the
    // direct map, and `destination_offset + count` stays within its 4 KiB.
    unsafe {
        core::ptr::copy_nonoverlapping(
            source.as_ptr(),
            (virtual_address.get() as usize + destination_offset) as *mut u8,
            count,
        );
    }
}

/// Map a guard-paged user stack at `stack_top` and return its base.
fn map_user_stack(space: &AddressSpace, stack_top: u64) -> Option<u64> {
    let stack_base = stack_top.checked_sub(USER_STACK_SIZE)?;
    let base_address = VirtAddr::try_new(stack_base)?;
    space
        .map_anon(
            base_address,
            USER_STACK_SIZE,
            Permissions::user_read_write(),
        )
        .ok()?;
    for page in 0..USER_STACK_PAGES {
        let virtual_address = VirtAddr::try_new(stack_base + page * PAGE_SIZE)?;
        let physical = frame::alloc_frame()?;
        if space
            .map_user_frame(virtual_address, physical, Permissions::user_read_write())
            .is_err()
        {
            let _ = frame::free_frame(physical);
            return None;
        }
    }
    Some(stack_base)
}

/// Build the initial user stack for a new process, returning the initial `RSP`.
fn build_user_stack(
    space: &AddressSpace,
    stack_top: u64,
    args: &[&[u8]],
    env: &[&[u8]],
    entry: u64,
) -> Option<u64> {
    map_user_stack(space, stack_top)?;

    let auxv = [(AT_PAGESZ, PAGE_SIZE), (AT_ENTRY, entry), (AT_NULL, 0)];
    let argc = args.len();
    let envc = env.len();
    let string_bytes: usize = args.iter().chain(env.iter()).map(|arg| arg.len() + 1).sum();
    let control_slots = 1 + argc + 1 + envc + 1 + 2 * auxv.len();
    let control_bytes = control_slots * 8;
    // Standard layout: RSP points at the control block. Strings live *above*
    // it, so the callee's downward-growing frame can never overwrite them.
    let total_bytes = control_bytes.checked_add(string_bytes)?;
    let rsp = stack_top.checked_sub(total_bytes as u64)?;
    let string_base = rsp + control_bytes as u64;

    let mut buffer = alloc::vec![0u8; total_bytes];
    let mut string_cursor = control_bytes;
    let mut arg_ptrs = alloc::vec![0u64; argc];
    let mut env_ptrs = alloc::vec![0u64; envc];
    for (index, arg) in args.iter().enumerate() {
        arg_ptrs[index] = string_base + (string_cursor - control_bytes) as u64;
        buffer[string_cursor..string_cursor + arg.len()].copy_from_slice(arg);
        string_cursor += arg.len() + 1; // + terminating NUL
    }
    for (index, entry) in env.iter().enumerate() {
        env_ptrs[index] = string_base + (string_cursor - control_bytes) as u64;
        buffer[string_cursor..string_cursor + entry.len()].copy_from_slice(entry);
        string_cursor += entry.len() + 1;
    }

    let control = &mut buffer[..control_bytes];
    let mut offset = 0usize;
    control[offset..offset + 8].copy_from_slice(&(argc as u64).to_le_bytes());
    offset += 8;
    for pointer in &arg_ptrs {
        control[offset..offset + 8].copy_from_slice(&pointer.to_le_bytes());
        offset += 8;
    }
    control[offset..offset + 8].copy_from_slice(&0u64.to_le_bytes()); // argv terminator
    offset += 8;
    for pointer in &env_ptrs {
        control[offset..offset + 8].copy_from_slice(&pointer.to_le_bytes());
        offset += 8;
    }
    control[offset..offset + 8].copy_from_slice(&0u64.to_le_bytes()); // envp terminator
    offset += 8;
    for (kind, value) in auxv {
        control[offset..offset + 8].copy_from_slice(&kind.to_le_bytes());
        control[offset + 8..offset + 16].copy_from_slice(&value.to_le_bytes());
        offset += 16;
    }
    debug_assert_eq!(offset, control_bytes);

    write_user_bytes(space, rsp, &buffer)?;
    Some(rsp)
}

/// Build the initial stack for a user thread, returning the initial `RSP`.
///
/// A thread entry is an ordinary System V function: it expects a return address
/// at `[RSP]` and `RSP % 16 == 8` on entry. We place `return_rip` there so a
/// returning entry reaches a userland `thread_exit` trampoline instead of
/// popping `argc` (zero) and jumping to address zero.
fn build_thread_stack(space: &AddressSpace, stack_top: u64, return_rip: u64) -> Option<u64> {
    map_user_stack(space, stack_top)?;
    let rsp = stack_top.checked_sub(8)?;
    write_user_bytes(space, rsp, &return_rip.to_le_bytes())?;
    Some(rsp)
}

/// Write `data` into a user address space through the direct map.
fn write_user_bytes(space: &AddressSpace, address: u64, data: &[u8]) -> Option<()> {
    let mut written = 0usize;
    while written < data.len() {
        let virtual_address = address.checked_add(written as u64)?;
        let page = virtual_address & !(PAGE_SIZE - 1);
        let page_address = VirtAddr::try_new(page)?;
        let within_page = (virtual_address - page) as usize;
        let translation = space.translate(page_address)?;
        let frame_virt = frame::phys_to_virt(translation.physical)?;
        let chunk = (PAGE_SIZE as usize - within_page).min(data.len() - written);
        // SAFETY: the page is mapped and exclusively owned by this address
        // space; `within_page + chunk` stays within the 4 KiB frame.
        unsafe {
            core::ptr::copy_nonoverlapping(
                data[written..written + chunk].as_ptr(),
                (frame_virt.get() as usize + within_page) as *mut u8,
                chunk,
            );
        }
        written += chunk;
    }
    Some(())
}

/// Choose a randomized, page-aligned stack top in the top of user space.
fn random_stack_top() -> u64 {
    let mut bytes = [0u8; 8];
    rand::fill_bytes(&mut bytes);
    let random = u64::from_le_bytes(bytes);
    let offset = random % STACK_RANDOM_WINDOW;
    let base = STACK_TOP_MAX - STACK_RANDOM_WINDOW;
    (base + offset) & !(PAGE_SIZE - 1)
}

/// Read a `u64` back out of a user address space (for the self-test).
#[cfg(feature = "selftest")]
fn read_user_u64(space: &AddressSpace, address: u64) -> Option<u64> {
    let page_address = VirtAddr::try_new(address & !(PAGE_SIZE - 1))?;
    let within_page = (address - page_address.get()) as usize;
    let translation = space.translate(page_address)?;
    let frame_virt = frame::phys_to_virt(translation.physical)?;
    // SAFETY: the page is mapped and owned; the read stays within the frame.
    Some(unsafe {
        core::ptr::read_unaligned((frame_virt.get() as usize + within_page) as *const u64)
    })
}

/// Build a minimal, valid ELF64 image with one read/execute segment at
/// `0x400000`, for the kernel-side loader self-test.
#[cfg(feature = "selftest")]
fn minimal_test_elf() -> [u8; 128] {
    let mut bytes = [0u8; 128];
    bytes[0..4].copy_from_slice(&centaur_elf::ELF_MAGIC);
    bytes[4] = 2; // ELFCLASS64
    bytes[5] = 1; // ELFDATA2LSB
    bytes[6] = 1;
    bytes[16] = 2; // ET_EXEC
    bytes[18] = 62; // EM_X86_64
    bytes[20] = 1;
    bytes[24..32].copy_from_slice(&0x400000u64.to_le_bytes()); // entry
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    bytes[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
    let ph = 64;
    bytes[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    bytes[ph + 4..ph + 8].copy_from_slice(&(centaur_elf::PF_R | centaur_elf::PF_X).to_le_bytes());
    bytes[ph + 8..ph + 16].copy_from_slice(&0u64.to_le_bytes()); // p_offset
    bytes[ph + 16..ph + 24].copy_from_slice(&0x400000u64.to_le_bytes()); // p_vaddr
    bytes[ph + 32..ph + 40].copy_from_slice(&128u64.to_le_bytes()); // p_filesz
    bytes[ph + 40..ph + 48].copy_from_slice(&128u64.to_le_bytes()); // p_memsz
    bytes[ph + 48..ph + 56].copy_from_slice(&4096u64.to_le_bytes()); // p_align
    bytes
}

/// Run the loader/process self-tests. Returns `true` when every check passes.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let mut passed = true;

    // A malformed image is rejected cleanly.
    passed &= load(&[0u8; 64], &[], &[]).is_none();

    // A valid image loads: its segment is mapped, its stack is set up, and the
    // registry assigns a pid.
    let elf = minimal_test_elf();
    let loaded = load(&elf, &[b"init", b"--test"], &[b"MODE=test"]);
    match loaded {
        Some(image) => {
            passed &= image.entry < USER_SPACE_END;
            passed &= image.user_rsp < USER_SPACE_END;
            passed &= VirtAddr::try_new(0x400000)
                .is_some_and(|address| image.space.translate(address).is_some());
            // argc == 2, argv[0] points at a string, and the argv terminator is
            // zero.
            passed &= read_user_u64(&image.space, image.user_rsp) == Some(2);
            passed &= read_user_u64(&image.space, image.user_rsp + 8).is_some_and(|p| p != 0);
            passed &= read_user_u64(&image.space, image.user_rsp + 24) == Some(0);
            image.space.destroy();
        }
        None => passed = false,
    }

    if passed {
        crate::kqtest!("QTEST: process ok");
    } else {
        warn!(target: "process", "process self-test failed");
    }
    passed
}

/// Run the process-lifecycle self-tests: capabilities are the only authority,
/// `kill` requires the `KILL` right, and `wait` returns the exit status.
#[cfg(feature = "selftest")]
pub fn lifecycle_self_test() -> bool {
    use crate::kobject::KernelObject;
    use crate::vmo::Vmo;

    let mut passed = true;

    // Synthetic parent process (not registered).
    let Some(parent_space) = AddressSpace::new_user() else {
        return false;
    };
    let mut parent = Process {
        pid: 0,
        name: String::from("self-test"),
        address_space: parent_space,
        threads: Vec::new(),
        exit_status: core::sync::atomic::AtomicI32::new(i32::MIN),
        handles: HandleTable::new(),
        handles_lock: centaur_lock::IrqSpinLock::new(()),
        threads_lock: centaur_lock::IrqSpinLock::new(()),
        live_threads: core::sync::atomic::AtomicU32::new(1),
        kill_pending: core::sync::atomic::AtomicBool::new(false),
        parent: None,
        state: core::sync::atomic::AtomicU8::new(0),
        exited: WaitQueue::new(),
    };
    let parent_ptr: *mut Process = &mut parent;

    // A VMO handle (the child executable) and a "secret" handle the child is not
    // given.
    let elf = minimal_test_elf().to_vec();
    let vmo_handle = parent.handles.insert(
        KernelObject::Vmo(Arc::new(Vmo::new(elf.clone()))),
        Rights::READ | Rights::MAP | Rights::DUP,
    );
    let secret_handle = parent.handles.insert(
        KernelObject::Vmo(Arc::new(Vmo::new(Vec::new()))),
        Rights::READ,
    );

    // --- A child cannot use a capability it was not given ---
    let transfer = CapTransfer {
        handle: vmo_handle.to_raw(),
        rights: Rights::READ.bits() as u64,
    };
    let (child, _entry, _user_rsp) =
        match create_child(parent_ptr, &elf, "child", &[transfer], &[], &[]) {
            Ok(child) => child,
            Err(_) => return false,
        };
    let child_pid = child.pid;
    // The child holds exactly the transferred capability, attenuated to READ.
    passed &= child.handles.len() == 1;
    passed &= child
        .handles
        .get(Handle::from_raw(secret_handle.to_raw()))
        .is_none();

    // --- kill without the KILL right fails ---
    let no_kill = parent
        .handles
        .insert(KernelObject::Process(Arc::clone(&child)), Rights::WAIT);
    passed &= kill(parent_ptr, no_kill.to_raw()) == Err(Error::Ecapdenied);

    // --- wait returns the exit status ---
    let child_ptr = Arc::as_ptr(&child).cast_mut();
    // SAFETY: `child` is live and registered.
    unsafe {
        (*child_ptr)
            .state
            .store(STATE_ZOMBIE, core::sync::atomic::Ordering::Release);
        (*child_ptr)
            .exit_status
            .store(42, core::sync::atomic::Ordering::Release);
    }
    let wait_handle = parent
        .handles
        .insert(KernelObject::Process(Arc::clone(&child)), Rights::WAIT);
    passed &= wait(parent_ptr, wait_handle.to_raw()) == Ok(42);

    // The reaped child is gone from the registry.
    passed &= find_process(child_pid).is_null();

    if passed {
        crate::kqtest!("QTEST: lifecycle ok");
    } else {
        warn!(target: "process", "lifecycle self-test failed");
    }
    passed
}
