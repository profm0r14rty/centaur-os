//! Per-CPU data reached through `IA32_GS_BASE`.
//!
//! Even though Phase 4 runs on one CPU, the scheduler already addresses its
//! state through a [`PerCpu`] record rather than a global. That keeps the hot
//! path (`current_thread`, `cpu_id`, the preemption counter) free of locks and
//! makes the later SMP work a matter of installing one record per CPU.
//!
//! `IA32_GS_BASE` points at the record in kernel mode. `IA32_KERNEL_GS_BASE` is
//! zeroed here and is reserved for the future `swapgs` path: when ring 3
//! arrives, `swapgs` will exchange the two so that `GS` again selects this
//! record inside the kernel. Phase 4 never executes `swapgs` with a user GS.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::cpu;
use crate::sync::SyncUnsafeCell;
use crate::thread::Thread;

/// Maximum number of CPUs the per-CPU array can describe.
pub const MAX_CPUS: usize = 8;
/// `IA32_GS_BASE` MSR.
const IA32_GS_BASE: u32 = 0xC000_0101;
/// `IA32_KERNEL_GS_BASE` MSR.
const IA32_KERNEL_GS_BASE: u32 = 0xC000_0102;

/// Byte offset of `cpu_id` in [`PerCpu`] (fixed by `#[repr(C)]`).
const CPU_ID_OFFSET: u32 = 0;
/// Byte offset of `current` in [`PerCpu`].
const CURRENT_OFFSET: u32 = 8;
/// Byte offset of `idle` in [`PerCpu`].
const IDLE_OFFSET: u32 = 16;
/// Byte offset of `preempt_disable` in [`PerCpu`].
const PREEMPT_OFFSET: u32 = 24;
/// Byte offset of `need_resched` in [`PerCpu`].
const NEED_RESCHED_OFFSET: u32 = 28;
/// Byte offset of `kernel_stack` in [`PerCpu`].
const KERNEL_STACK_OFFSET: u32 = 40;

/// Scheduler state owned by one CPU.
#[repr(C)]
pub struct PerCpu {
    /// Architectural APIC/CPU identifier.
    pub cpu_id: u32,
    padding: u32,
    /// Currently running thread.
    pub current: *mut Thread,
    /// This CPU's idle thread.
    pub idle: *mut Thread,
    /// Nesting depth of preemption-disable regions.
    pub preempt_disable: u32,
    /// Set when `schedule` should run at the next safe point.
    pub need_resched: u32,
    /// User `RSP` stashed on system-call entry.
    // Read and written only by the system-call entry assembly through its fixed
    // GS offset, so Rust cannot see the accesses.
    #[allow(dead_code)]
    pub user_rsp: u64,
    /// Top of the current thread's kernel stack, used by the system-call entry
    /// to switch off the user stack.
    pub kernel_stack: u64,
}

impl PerCpu {
    /// Create an empty record for `cpu_id`.
    pub const fn new(cpu_id: u32) -> Self {
        Self {
            cpu_id,
            padding: 0,
            current: core::ptr::null_mut(),
            idle: core::ptr::null_mut(),
            preempt_disable: 0,
            need_resched: 0,
            user_rsp: 0,
            kernel_stack: 0,
        }
    }
}

// SAFETY: the record is installed in a static and its mutable fields are only
// changed through the GS-relative assembly helpers below, with one CPU in
// Phase 4. The pointers refer to thread objects owned for the kernel lifetime.
unsafe impl Send for PerCpu {}

/// The per-CPU records. Only entry zero is used in Phase 4.
///
/// `SyncUnsafeCell` keeps the array in writable data: the record is mutated
/// through GS-relative assembly, which the compiler cannot see.
static PERCPU: [SyncUnsafeCell<PerCpu>; MAX_CPUS] = [
    SyncUnsafeCell::new(PerCpu::new(0)),
    SyncUnsafeCell::new(PerCpu::new(1)),
    SyncUnsafeCell::new(PerCpu::new(2)),
    SyncUnsafeCell::new(PerCpu::new(3)),
    SyncUnsafeCell::new(PerCpu::new(4)),
    SyncUnsafeCell::new(PerCpu::new(5)),
    SyncUnsafeCell::new(PerCpu::new(6)),
    SyncUnsafeCell::new(PerCpu::new(7)),
];

/// Set once the GS base has been installed.
static INITIALISED: AtomicBool = AtomicBool::new(false);

/// Install the boot CPU's per-CPU record in `IA32_GS_BASE`.
///
/// Returns the CPU id stored in the record. Called once, after paging is active
/// and before any thread or scheduler code touches per-CPU state.
pub fn init() -> u32 {
    let id = cpu::id().min((MAX_CPUS - 1) as u32);
    let record = PERCPU[id as usize].get() as u64;
    cpu::wrmsr(IA32_GS_BASE, record);
    // Reserved for the future `swapgs`: zero means "no user GS base".
    cpu::wrmsr(IA32_KERNEL_GS_BASE, 0);
    let installed = cpu::rdmsr(IA32_GS_BASE);
    INITIALISED.store(installed == record, Ordering::Release);
    id
}

/// Whether [`init`] installed a valid GS base.
pub fn is_initialised() -> bool {
    INITIALISED.load(Ordering::Acquire)
}

/// The id of the current CPU, read from `GS:0`.
pub fn cpu_id() -> u32 {
    let value: u32;
    // SAFETY: `init` installed a `PerCpu` record as the GS base, and the field
    // at offset zero is a `u32`. Before `init` the GS base is zero, so this is
    // only called from scheduler code after installation.
    unsafe {
        core::arch::asm!(
            "mov {value:e}, dword ptr gs:[{offset}]",
            value = out(reg) value,
            offset = const CPU_ID_OFFSET,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

/// The currently running thread, read from `GS:8`.
pub fn current() -> *mut Thread {
    let value: u64;
    // SAFETY: as in `cpu_id`; offset 8 holds the `current` pointer.
    unsafe {
        core::arch::asm!(
            "mov {value}, qword ptr gs:[{offset}]",
            value = out(reg) value,
            offset = const CURRENT_OFFSET,
            options(nomem, nostack, preserves_flags),
        );
    }
    value as *mut Thread
}

/// Store the currently running thread in `GS:8`.
///
/// # Safety
///
/// `thread` must point at a live `Thread` that owns the current kernel stack.
pub unsafe fn set_current(thread: *mut Thread) {
    // SAFETY: the caller guarantees the pointer is valid; the store only
    // updates per-CPU scheduler state.
    unsafe {
        core::arch::asm!(
            "mov qword ptr gs:[{offset}], {value}",
            offset = const CURRENT_OFFSET,
            value = in(reg) thread,
            options(nostack, preserves_flags),
        );
    }
}

/// Read this CPU's idle thread pointer.
pub fn idle() -> *mut Thread {
    let value: u64;
    // SAFETY: offset 16 holds the `idle` pointer.
    unsafe {
        core::arch::asm!(
            "mov {value}, qword ptr gs:[{offset}]",
            value = out(reg) value,
            offset = const IDLE_OFFSET,
            options(nomem, nostack, preserves_flags),
        );
    }
    value as *mut Thread
}

/// Store this CPU's idle thread pointer.
///
/// # Safety
///
/// `thread` must be the live idle thread of the current CPU.
pub unsafe fn set_idle(thread: *mut Thread) {
    // SAFETY: see `set_current`; the caller owns the idle thread.
    unsafe {
        core::arch::asm!(
            "mov qword ptr gs:[{offset}], {value}",
            offset = const IDLE_OFFSET,
            value = in(reg) thread,
            options(nostack, preserves_flags),
        );
    }
}

/// Store the current thread's kernel stack top for the system-call entry path.
///
/// The scheduler updates this in lockstep with `TSS.RSP0` so the `syscall`
/// entry can switch from the user stack to the right kernel stack.
///
/// # Safety
///
/// `top` must be the exclusive top of the current thread's mapped kernel stack.
pub unsafe fn set_kernel_stack(top: u64) {
    // SAFETY: the caller guarantees `top` is a valid kernel-stack top; the
    // store only updates per-CPU scratch used by the syscall entry.
    unsafe {
        core::arch::asm!(
            "mov qword ptr gs:[{offset}], {value}",
            offset = const KERNEL_STACK_OFFSET,
            value = in(reg) top,
            options(nostack, preserves_flags),
        );
    }
}

/// The current thread's kernel stack top recorded by the scheduler.
pub fn kernel_stack() -> u64 {
    let value: u64;
    // SAFETY: offset 40 holds the `kernel_stack` field installed by `init`.
    unsafe {
        core::arch::asm!(
            "mov {value}, qword ptr gs:[{offset}]",
            value = out(reg) value,
            offset = const KERNEL_STACK_OFFSET,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

/// RAII guard that keeps the scheduler from preempting the current thread.
///
/// Nested guards are counted. The timer still runs and still ages threads and
/// expires sleepers; it only defers the context switch until the outermost
/// guard is dropped.
#[must_use = "dropping the guard re-enables preemption"]
pub struct PreemptGuard {
    _private: (),
}

impl Drop for PreemptGuard {
    fn drop(&mut self) {
        preempt_decrement();
    }
}

/// Disable preemption until the returned guard is dropped.
pub fn preempt_disable() -> PreemptGuard {
    preempt_increment();
    PreemptGuard { _private: () }
}

/// Increment the per-CPU preemption nesting counter.
fn preempt_increment() -> u32 {
    let previous: u32;
    // SAFETY: a read-modify-write of the per-CPU counter. One CPU exists in
    // Phase 4, and the counter is only touched with interrupts disabled or by
    // the owning thread itself.
    unsafe {
        core::arch::asm!(
            "mov {previous:e}, dword ptr gs:[{offset}]",
            "add dword ptr gs:[{offset}], 1",
            previous = out(reg) previous,
            offset = const PREEMPT_OFFSET,
            options(nostack, preserves_flags),
        );
    }
    previous
}

/// Decrement the per-CPU preemption nesting counter.
fn preempt_decrement() -> u32 {
    let previous: u32;
    // SAFETY: mirrors `preempt_increment`; guards are balanced by construction.
    unsafe {
        core::arch::asm!(
            "mov {previous:e}, dword ptr gs:[{offset}]",
            "sub dword ptr gs:[{offset}], 1",
            previous = out(reg) previous,
            offset = const PREEMPT_OFFSET,
            options(nostack, preserves_flags),
        );
    }
    previous.saturating_sub(1)
}

/// Whether preemption is currently disabled.
pub fn preempt_disabled() -> bool {
    let value: u32;
    // SAFETY: read-only access to the per-CPU counter.
    unsafe {
        core::arch::asm!(
            "mov {value:e}, dword ptr gs:[{offset}]",
            value = out(reg) value,
            offset = const PREEMPT_OFFSET,
            options(nomem, nostack, preserves_flags),
        );
    }
    value != 0
}

/// Request a reschedule at the next safe point.
pub fn request_resched() {
    // SAFETY: store to the per-CPU reschedule flag.
    unsafe {
        core::arch::asm!(
            "mov dword ptr gs:[{offset}], 1",
            offset = const NEED_RESCHED_OFFSET,
            options(nostack, preserves_flags),
        );
    }
}

/// Consume and clear the reschedule request.
pub fn take_resched() -> bool {
    let value: u32;
    // SAFETY: exchange the per-CPU flag with zero.
    unsafe {
        core::arch::asm!(
            "xchg dword ptr gs:[{offset}], {zero:e}",
            offset = const NEED_RESCHED_OFFSET,
            zero = inout(reg) 0u32 => value,
            options(nostack, preserves_flags),
        );
    }
    value != 0
}
