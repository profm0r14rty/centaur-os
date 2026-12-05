//! Threads in the current process.

use crate::error::{check, Result};
use crate::sys;

/// A handle to a thread created with [`spawn`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thread {
    id: u64,
}

impl Thread {
    /// The kernel thread id.
    pub fn id(self) -> u64 {
        self.id
    }
}

/// Create a thread that runs `entry`.
///
/// The new thread gets a fresh user stack from the kernel. It shares the
/// process address space and capability table, so handles are usable from both
/// threads (the kernel serialises handle-table access per syscall).
pub fn spawn(entry: extern "C" fn()) -> Result<Thread> {
    spawn_on(entry, 0)
}

/// Create a thread restricted to the CPUs in `affinity_mask`.
///
/// A zero mask allows every online CPU.
pub fn spawn_on(entry: extern "C" fn(), affinity_mask: u64) -> Result<Thread> {
    let id = check(sys::thread_create(
        entry,
        affinity_mask,
        exit_trampoline as *const () as u64,
    ))?;
    Ok(Thread { id: id as u64 })
}

/// Return address for a new thread: terminate it when its entry returns.
///
/// The kernel installs this in the initial return slot. Without it, returning
/// from a thread entry pops the `argc` word (zero) and faults at address zero.
pub extern "C" fn exit_trampoline() -> ! {
    sys::thread_exit()
}

/// Yield the CPU.
pub fn yield_now() {
    sys::yield_now();
}

/// Sleep for `nanos` nanoseconds.
pub fn sleep_ns(nanos: u64) {
    sys::sleep_ns(nanos);
}
