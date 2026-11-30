//! `wait_many`: block until one of several IPC objects is ready.
//!
//! The first implementation polls at 1 ms and returns the index of the first
//! ready handle. This keeps the multi-object wait simple and safe; a later ADR
//! can replace it with per-object waiter registration without changing the ABI.
//!
//! Readiness is object-specific:
//!
//! * a signal is ready when it is set;
//! * a channel end is ready when a message is queued or the peer has closed;
//! * a ring is ready when the completion queue has unread entries.

use centaur_abi::{Error, WAIT_MANY_MAX};
use centaur_cap::{Handle, Rights};

use crate::kobject::KernelObject;
use crate::process::Process;
use crate::{sched, timer};

/// How long one poll sleeps.
const POLL_NS: u64 = 1_000_000;

/// `wait_many(handles, count, mask, timeout_ns)`.
///
/// `mask` selects handles by bit; zero means "every handle".
pub fn wait_many(
    process: *mut Process,
    handles: &[u64],
    mask: u64,
    timeout_ns: u64,
) -> Result<u64, Error> {
    if process.is_null() {
        return Err(Error::Eperm);
    }
    if handles.is_empty() || handles.len() > WAIT_MANY_MAX {
        return Err(Error::Einval);
    }
    let deadline = deadline_for(timeout_ns);
    loop {
        for (index, raw) in handles.iter().enumerate() {
            if mask != 0 && mask & (1 << index) == 0 {
                continue;
            }
            // SAFETY: `process` is live and owned by the calling thread.
            let (object, rights) = unsafe { resolve(process, *raw)? };
            if !rights.contains(Rights::WAIT) {
                return Err(Error::Eperm);
            }
            let ready = match object {
                KernelObject::Signal(signal) => signal.is_set(),
                KernelObject::Channel(end) => end.ready(),
                KernelObject::Ring(ring) => ring.ready()?,
                _ => return Err(Error::Einval),
            };
            if ready {
                return Ok(index as u64);
            }
        }
        if timeout_ns == 0 {
            return Err(Error::Etimeout);
        }
        if let Some(deadline) = deadline {
            if sched::now_ticks() >= deadline {
                return Err(Error::Etimeout);
            }
            if timer::tick_hz() == 0 {
                return Err(Error::Etimeout);
            }
        }
        sched::sleep_ns(POLL_NS);
        if crate::thread::interrupted() {
            return Err(Error::Eintr);
        }
    }
}

/// Convert a nanosecond timeout into an absolute tick deadline.
fn deadline_for(timeout_ns: u64) -> Option<u64> {
    if timeout_ns == centaur_abi::IPC_INFINITE {
        return None;
    }
    let hz = u64::from(timer::tick_hz().max(1));
    let ticks = timeout_ns.saturating_mul(hz).div_ceil(1_000_000_000);
    Some(sched::now_ticks().saturating_add(ticks))
}

/// Resolve a handle and its table rights.
///
/// # Safety
///
/// `process` must be the live process whose thread is waiting.
unsafe fn resolve(process: *mut Process, raw: u64) -> Result<(KernelObject, Rights), Error> {
    let handle = Handle::from_raw(raw);
    // SAFETY: the caller guarantees `process` is live; the helper locks the
    // table and the clone ends before the poll sleeps.
    unsafe { crate::process::resolve_handle_locked(process, handle) }
}

/// Run a small wait-many self-test with a synthetic process.
pub fn self_test() -> bool {
    use alloc::sync::Arc;
    use alloc::vec::Vec;

    use crate::mm::address_space::AddressSpace;
    use crate::signal::Signal;
    use crate::sync::WaitQueue;

    let Some(space) = AddressSpace::new_user() else {
        return false;
    };
    let mut process = Process {
        pid: 0,
        name: alloc::string::String::from("test"),
        address_space: space,
        threads: Vec::new(),
        exit_status: core::sync::atomic::AtomicI32::new(i32::MIN),
        handles: centaur_cap::HandleTable::new(),
        handles_lock: centaur_lock::IrqSpinLock::new(()),
        threads_lock: centaur_lock::IrqSpinLock::new(()),
        live_threads: core::sync::atomic::AtomicU32::new(1),
        kill_pending: core::sync::atomic::AtomicBool::new(false),
        parent: None,
        state: core::sync::atomic::AtomicU8::new(0),
        exited: WaitQueue::new(),
    };
    let signal = Arc::new(Signal::new());
    let rights = Rights::READ | Rights::WAIT | Rights::SIGNAL;
    let handle = process
        .handles
        .insert(KernelObject::Signal(Arc::clone(&signal)), rights);
    let mut handles = [handle.to_raw()];
    let process_ptr: *mut Process = &mut process;

    let mut passed = true;
    // A clear signal times out immediately.
    passed &= wait_many(process_ptr, &handles, 0, 0) == Err(Error::Etimeout);
    // A set signal is ready at index zero.
    signal.set();
    passed &= wait_many(process_ptr, &handles, 0, 0) == Ok(0);
    // A mask that excludes the only handle times out rather than reporting it.
    passed &= wait_many(process_ptr, &handles, 0b10, 0) == Err(Error::Etimeout);
    // An invalid handle is rejected.
    handles[0] = u64::MAX;
    passed &= wait_many(process_ptr, &handles, 0, 0) == Err(Error::Ebadf);

    if passed {
        crate::kprintln!("QTEST: wait_many ok");
    }
    passed
}
