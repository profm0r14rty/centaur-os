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
use core::sync::atomic::{AtomicU64, Ordering};

use centaur_abi::{CapTransfer, Error};
use centaur_cap::{Handle, HandleTable, Rights};
use centaur_elf::{Elf, Segment};
use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_mm::paging::Permissions;
use centaur_mm::{PhysAddr, VirtAddr, PAGE_SIZE, USER_SPACE_END};
use centaur_sched::Class;

use crate::kobject::KernelObject;
use crate::mm::address_space::AddressSpace;
use crate::mm::{frame, stack};
use crate::sync::WaitQueue;
use crate::{percpu, rand, sched, thread};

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

/// Lifecycle state of a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessState {
    /// Running or runnable.
    Running,
    /// Exited and awaiting reaping by its parent.
    Zombie,
}

/// A running (or runnable) user process.
pub struct Process {
    /// Stable identifier, unique for the lifetime of the kernel.
    pub pid: u64,
    /// The process's user address space.
    pub address_space: AddressSpace,
    /// Ids of the process's threads.
    pub threads: Vec<u64>,
    /// Exit status once the process has exited, `None` while it runs.
    pub exit_status: Option<i32>,
    /// The process's capability handle table.
    pub handles: HandleTable<KernelObject>,
    /// Parent process pid, or `None` for the root process.
    pub parent: Option<u64>,
    /// Lifecycle state.
    pub state: ProcessState,
    /// Woken when the process exits, so a waiting parent can reap it.
    pub exited: WaitQueue,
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
pub fn load(bytes: &[u8], args: &[&[u8]]) -> Option<LoadedImage> {
    let elf = Elf::parse(bytes).ok()?;
    let mut space = AddressSpace::new_user()?;
    map_segments(&mut space, bytes, &elf).ok()?;
    let stack_top = random_stack_top();
    let user_rsp = build_user_stack(&mut space, stack_top, args, elf.entry())?;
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
    spawn_from_elf_with_caps(bytes, name, args, &[])
}

/// Load `bytes` and spawn it with an initial capability set.
///
/// The capabilities are inserted in order, so PID 1's first capability is its
/// bootstrap root (handle index 0, generation 0) when the kernel supplies one.
pub fn spawn_from_elf_with_caps(
    bytes: &[u8],
    name: &str,
    args: &[&[u8]],
    caps: &[(KernelObject, Rights)],
) -> Option<u64> {
    let image = load(bytes, args)?;

    let mut handles = HandleTable::new();
    for (object, rights) in caps {
        handles.insert(object.clone(), *rights);
    }

    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let process = Arc::new(Process {
        pid,
        address_space: image.space,
        threads: Vec::new(),
        exit_status: None,
        handles,
        parent: None,
        state: ProcessState::Running,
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
    unsafe { (*pointer).threads.push(thread_id) };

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
            // SAFETY: `process` points at a live process in the registry.
            let pid = unsafe {
                (*process).exit_status = Some(status);
                (*process).state = ProcessState::Zombie;
                (*process).exited.wake_all();
                (*process).pid
            };
            info!(target: "process", "process {pid} exited with status {status}");
            reparent_children(pid);
        }
    }
    sched::exit_current()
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

/// The current thread's process, or null for a kernel thread.
pub fn current_process() -> *mut Process {
    let current = thread::current();
    if current.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `current` is a live thread owned by the scheduler.
    unsafe { (*current).process }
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
    // SAFETY: `process` is live; its table is only mutated by the owning thread.
    let (object, rights) = unsafe {
        let object = (*process).handles.get(handle).ok_or(Error::Ebadf)?.clone();
        let rights = (*process).handles.rights(handle).ok_or(Error::Ebadf)?;
        (object, rights)
    };
    if !rights.contains(required) {
        return Err(Error::Eperm);
    }
    Ok(object)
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
/// capabilities (each attenuated). Returns the child pid.
pub fn proc_spawn(
    parent: *mut Process,
    vmo_handle: u64,
    caps_ptr: u64,
    caps_len: u64,
) -> Result<u64, Error> {
    let parent = non_null_process(parent)?;
    let object = resolve_handle(parent, vmo_handle, Rights::READ)?;
    let vmo = match &object {
        KernelObject::Vmo(vmo) => vmo,
        _ => return Err(Error::Eperm),
    };

    // Copy the capability-transfer list from the parent's user memory.
    let count = caps_len as usize;
    let mut caps = alloc::vec![CapTransfer::default(); count];
    if count > 0 {
        let byte_len = count
            .checked_mul(size_of::<CapTransfer>())
            .ok_or(Error::Einval)?;
        // SAFETY: `caps` is a `Vec<CapTransfer>`, so its pointer is aligned and
        // the byte slice covers the whole allocation.
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(caps.as_mut_ptr() as *mut u8, byte_len) };
        crate::mm::usercopy::copy_from_user(bytes, caps_ptr).map_err(|_| Error::Efault)?;
    }

    let bytes = vmo.read_all();
    spawn_child(parent, &bytes, &caps)
}

/// Create and register a child process, transferring only `initial_caps`
/// (each attenuated). Returns the child, its entry point, and its user stack
/// pointer, but does not spawn its main thread (used by the self-test).
fn create_child(
    parent: *mut Process,
    bytes: &[u8],
    initial_caps: &[CapTransfer],
) -> Result<(Arc<Process>, u64, u64), Error> {
    let image = load(bytes, &[]).ok_or(Error::Enoexec)?;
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
        address_space: image.space,
        threads: Vec::new(),
        exit_status: None,
        handles: HandleTable::new(),
        parent: parent_pid,
        state: ProcessState::Running,
        exited: WaitQueue::new(),
    });
    let child_ptr = Arc::as_ptr(&child).cast_mut();

    // Transfer only the listed capabilities, each attenuated. Nothing else is
    // granted (no ambient authority).
    if !parent.is_null() {
        for transfer in initial_caps {
            let handle = Handle::from_raw(transfer.handle);
            let mask = Rights::from_bits_retain(transfer.rights as u32);
            // SAFETY: `parent` is live; its table is only mutated by this thread.
            let (object, rights) = unsafe {
                let object = (*parent).handles.get(handle).ok_or(Error::Ebadf)?.clone();
                let rights = (*parent).handles.rights(handle).ok_or(Error::Ebadf)?;
                (object, rights)
            };
            let attenuated = rights & mask;
            // SAFETY: `child_ptr` is the process being constructed.
            unsafe { (*child_ptr).handles.insert(object, attenuated) };
        }
    }

    PROCESSES.lock().push(Arc::clone(&child));
    Ok((child, entry, user_rsp))
}

/// Load `bytes` as a child of `parent`, transferring only `initial_caps`.
fn spawn_child(
    parent: *mut Process,
    bytes: &[u8],
    initial_caps: &[CapTransfer],
) -> Result<u64, Error> {
    let (child, entry, user_rsp) = create_child(parent, bytes, initial_caps)?;
    let pid = child.pid;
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
    unsafe { (*child_ptr).threads.push(thread_id) };
    info!(target: "process", "spawned child process {pid}");
    Ok(pid)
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
        let state = unsafe { (*child_ptr).state };
        if state == ProcessState::Zombie {
            break;
        }
        // SAFETY: `child_ptr` is live.
        unsafe { (*child_ptr).exited.wait() };
    }

    let child = reap(child_pid).ok_or(Error::Echild)?;
    Ok(child.exit_status.unwrap_or(0) as u64)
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
    // Mark the target a zombie; its threads drain when they next exit. For a
    // single-threaded target this is a full termination.
    // SAFETY: `target` is a live process in the registry.
    unsafe {
        if (*target).state == ProcessState::Running {
            (*target).state = ProcessState::Zombie;
            (*target).exit_status = Some(-9); // SIGKILL-like
            (*target).exited.wake_all();
        }
    }
    info!(target: "process", "killed process {target_pid}");
    Ok(0)
}

/// `thread_create`: spawn a new thread in the current process at `entry_rip`.
pub fn thread_create(parent: *mut Process, entry_rip: u64) -> Result<u64, Error> {
    let parent = non_null_process(parent)?;
    let stack_top = random_stack_top();
    // SAFETY: `parent` is live and owns its address space; it is mutated only
    // from the current thread's syscall on a single CPU.
    let user_rsp =
        unsafe { build_user_stack(&mut (*parent).address_space, stack_top, &[], entry_rip) }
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
    let _guard = percpu::preempt_disable();
    let thread_id = sched::insert_thread(new_thread).ok_or(Error::Enomem)?;
    // SAFETY: `parent` is live.
    unsafe { (*parent).threads.push(thread_id) };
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
fn map_segments(space: &mut AddressSpace, bytes: &[u8], elf: &Elf) -> Result<(), LoadError> {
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

/// Build a guard-paged user stack at `stack_top`, returning the initial `RSP`.
fn build_user_stack(
    space: &mut AddressSpace,
    stack_top: u64,
    args: &[&[u8]],
    entry: u64,
) -> Option<u64> {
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

    let auxv = [(AT_PAGESZ, PAGE_SIZE), (AT_ENTRY, entry), (AT_NULL, 0)];
    let argc = args.len();
    let string_bytes: usize = args.iter().map(|arg| arg.len() + 1).sum();
    let control_slots = 1 + argc + 1 + 1 + 2 * auxv.len();
    let control_bytes = control_slots * 8;
    let rsp = stack_top.checked_sub(control_bytes as u64)?;

    let mut buffer = alloc::vec![0u8; string_bytes + control_bytes];
    let mut string_cursor = 0usize;
    let mut arg_ptrs = alloc::vec![0u64; argc];
    for (index, arg) in args.iter().enumerate() {
        arg_ptrs[index] = rsp - string_bytes as u64 + string_cursor as u64;
        buffer[string_cursor..string_cursor + arg.len()].copy_from_slice(arg);
        string_cursor += arg.len() + 1; // + terminating NUL
    }

    let control = &mut buffer[string_bytes..];
    let mut offset = 0usize;
    control[offset..offset + 8].copy_from_slice(&(argc as u64).to_le_bytes());
    offset += 8;
    for pointer in &arg_ptrs {
        control[offset..offset + 8].copy_from_slice(&pointer.to_le_bytes());
        offset += 8;
    }
    control[offset..offset + 8].copy_from_slice(&0u64.to_le_bytes()); // argv terminator
    offset += 8;
    control[offset..offset + 8].copy_from_slice(&0u64.to_le_bytes()); // empty envp
    offset += 8;
    for (kind, value) in auxv {
        control[offset..offset + 8].copy_from_slice(&kind.to_le_bytes());
        control[offset + 8..offset + 16].copy_from_slice(&value.to_le_bytes());
        offset += 16;
    }
    debug_assert_eq!(offset, control_bytes);

    write_user_bytes(space, rsp - string_bytes as u64, &buffer)?;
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
pub fn self_test() -> bool {
    let mut passed = true;

    // A malformed image is rejected cleanly.
    passed &= load(&[0u8; 64], &[]).is_none();

    // A valid image loads: its segment is mapped, its stack is set up, and the
    // registry assigns a pid.
    let elf = minimal_test_elf();
    let loaded = load(&elf, &[b"init", b"--test"]);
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
        crate::kprintln!("QTEST: process ok");
    } else {
        warn!(target: "process", "process self-test failed");
    }
    passed
}

/// Run the process-lifecycle self-tests: capabilities are the only authority,
/// `kill` requires the `KILL` right, and `wait` returns the exit status.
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
        address_space: parent_space,
        threads: Vec::new(),
        exit_status: None,
        handles: HandleTable::new(),
        parent: None,
        state: ProcessState::Running,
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
    let (child, _entry, _user_rsp) = match create_child(parent_ptr, &elf, &[transfer]) {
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
    passed &= kill(parent_ptr, no_kill.to_raw()) == Err(Error::Eperm);

    // --- wait returns the exit status ---
    let child_ptr = Arc::as_ptr(&child).cast_mut();
    // SAFETY: `child` is live and registered.
    unsafe {
        (*child_ptr).state = ProcessState::Zombie;
        (*child_ptr).exit_status = Some(42);
    }
    let wait_handle = parent
        .handles
        .insert(KernelObject::Process(Arc::clone(&child)), Rights::WAIT);
    passed &= wait(parent_ptr, wait_handle.to_raw()) == Ok(42);

    // The reaped child is gone from the registry.
    passed &= find_process(child_pid).is_null();

    if passed {
        crate::kprintln!("QTEST: lifecycle ok");
    } else {
        warn!(target: "process", "lifecycle self-test failed");
    }
    passed
}
