//! Capability system calls and the current-process resolution.
//!
//! Every capability operation goes through a [`Handle`]: there is no raw-id
//! access path. The handlers take the owning [`Process`] explicitly so they can
//! be driven from the syscall dispatcher (with the current process) and from the
//! kernel self-test (with a synthetic process).

use centaur_abi::Error;
use centaur_cap::{CapError, Handle, Rights};

use crate::process::Process;
use crate::thread;

/// The current thread's process, or null for a kernel thread.
pub fn current_process() -> *mut Process {
    let current = thread::current();
    if current.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `current` is a live thread owned by the scheduler.
    unsafe { (*current).process }
}

/// `cap_dup`: duplicate `handle_raw` with rights attenuated to `rights_mask`.
pub fn dup(process: *mut Process, handle_raw: u64, rights_mask: u64) -> Result<u64, Error> {
    let process = non_null(process)?;
    let handle = Handle::from_raw(handle_raw);
    let rights = Rights::from_bits_retain(rights_mask as u32);
    // SAFETY: `process` is a live process; its handle table is mutated only from
    // the owning thread's syscall or the single-threaded self-test.
    let new_handle = unsafe { (*process).handles.dup(handle, rights) }.map_err(map_error)?;
    Ok(new_handle.to_raw())
}

/// `cap_drop`: drop `handle_raw`.
pub fn drop_handle(process: *mut Process, handle_raw: u64) -> Result<u64, Error> {
    let process = non_null(process)?;
    let handle = Handle::from_raw(handle_raw);
    // SAFETY: as in `dup`.
    if unsafe { (*process).handles.drop(handle) } {
        Ok(0)
    } else {
        Err(Error::Ebadf)
    }
}

/// `cap_info`: query a handle's object kind and rights.
///
/// Returns a packed `u64`: the object kind in the low 32 bits and the rights
/// bitmask in the high 32 bits.
pub fn info(process: *mut Process, handle_raw: u64) -> Result<u64, Error> {
    let process = non_null(process)?;
    let handle = Handle::from_raw(handle_raw);
    // SAFETY: `process` is a live process; its handle table is only mutated by
    // the owning thread, and both accesses here are read-only.
    let (kind, rights) = unsafe {
        let object = (*process).handles.get(handle).ok_or(Error::Ebadf)?;
        let rights = (*process)
            .handles
            .rights(handle)
            .map(|rights| rights.bits())
            .unwrap_or(0);
        (object.kind(), rights)
    };
    Ok((kind as u64) | ((rights as u64) << 32))
}

/// Reject a null process (a kernel thread has no capability table).
fn non_null(process: *mut Process) -> Result<*mut Process, Error> {
    if process.is_null() {
        Err(Error::Eperm)
    } else {
        Ok(process)
    }
}

/// Map a [`CapError`] to its ABI [`Error`].
fn map_error(error: CapError) -> Error {
    match error {
        CapError::BadHandle => Error::Ebadf,
        CapError::MissingRight => Error::Eperm,
    }
}

/// Run the capability self-test against a synthetic process.
pub fn self_test() -> bool {
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use centaur_cap::{HandleTable, Rights};

    use crate::kobject::{KernelObject, KIND_VMO};
    use crate::mm::address_space::AddressSpace;
    use crate::vmo::Vmo;

    let Some(address_space) = AddressSpace::new_user() else {
        return false;
    };
    let mut process = Process {
        pid: 0,
        name: alloc::string::String::from("test"),
        address_space,
        threads: Vec::new(),
        exit_status: None,
        handles: HandleTable::new(),
        parent: None,
        state: crate::process::ProcessState::Running,
        exited: crate::sync::WaitQueue::new(),
    };
    let process_ptr: *mut Process = &mut process;
    let mut passed = true;

    // A VMO handle with broad rights.
    let handle = process.handles.insert(
        KernelObject::Vmo(Arc::new(Vmo::new(Vec::new()))),
        Rights::READ | Rights::MAP | Rights::DUP,
    );

    // dup attenuates rights (rights only decrease).
    let attenuated = match dup(process_ptr, handle.to_raw(), Rights::READ.bits() as u64) {
        Ok(raw) => {
            let info = info(process_ptr, raw).expect("dup handle resolves");
            passed &= info & 0xFFFF_FFFF == KIND_VMO as u64;
            passed &= info >> 32 == Rights::READ.bits() as u64;
            Handle::from_raw(raw)
        }
        Err(_) => return false,
    };

    // cap_info reports the original rights unchanged.
    passed &= info(process_ptr, handle.to_raw())
        .map(|info| {
            info & 0xFFFF_FFFF == KIND_VMO as u64
                && info >> 32 == (Rights::READ | Rights::MAP | Rights::DUP).bits() as u64
        })
        .unwrap_or(false);

    // dup without the DUP right is rejected.
    let no_dup = process.handles.insert(
        KernelObject::Vmo(Arc::new(Vmo::new(Vec::new()))),
        Rights::READ,
    );
    passed &= dup(process_ptr, no_dup.to_raw(), Rights::READ.bits() as u64) == Err(Error::Eperm);

    // Dropping a handle makes it stale.
    passed &= drop_handle(process_ptr, attenuated.to_raw()) == Ok(0);
    passed &= info(process_ptr, attenuated.to_raw()) == Err(Error::Ebadf);
    passed &= drop_handle(process_ptr, attenuated.to_raw()) == Err(Error::Ebadf);

    if passed {
        crate::kprintln!("QTEST: cap ok");
    }
    passed
}
