//! Per-CPU data reached through `IA32_GS_BASE`.
//!
//! Every CPU owns one [`PerCpuData`] record in a [`PerCpu`] array. The record
//! is also the GS base in kernel mode, so the scheduler's hot path
//! (`current`, `cpu_id`, the preemption counter) needs no lock and no memory
//! ordering: it cannot race with another CPU because every CPU only ever
//! addresses its own record through `GS:`.
//!
//! The field offsets are part of the ABI with the inline assembly below and
//! with the system-call entry stubs. They are checked at compile time.
//!
//! `IA32_KERNEL_GS_BASE` is zeroed on every CPU and is reserved for the
//! `swapgs` path: when ring 3 arrives, `swapgs` exchanges the two so that `GS`
//! again selects this record inside the kernel.
//!
//! # Generality
//!
//! [`PerCpu<T>`] is the general form: a `Sync` array indexed by dense CPU
//! number. The boot CPU is always index 0. The scheduler record uses
//! [`PerCpu<PerCpuData>`], but nothing about the type is scheduler-specific.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::cpu;
use centaur_cpu::descriptor::Tss;

use crate::gdt;
use crate::sync::SyncUnsafeCell;
use crate::thread::Thread;

/// Maximum number of CPUs this kernel describes.
pub const MAX_CPUS: usize = 8;
/// Dense index of the bootstrap processor.
pub const BOOT_CPU: u32 = 0;

/// `IA32_GS_BASE` MSR.
const IA32_GS_BASE: u32 = 0xC000_0101;
/// `IA32_KERNEL_GS_BASE` MSR.
const IA32_KERNEL_GS_BASE: u32 = 0xC000_0102;

/// Byte offset of `cpu_id` in [`PerCpuData`] (fixed by `#[repr(C)]`).
const CPU_ID_OFFSET: u32 = 0;
/// Byte offset of `apic_id` in [`PerCpuData`].
const APIC_ID_OFFSET: u32 = 4;
/// Byte offset of `current` in [`PerCpuData`].
const CURRENT_OFFSET: u32 = 8;
/// Byte offset of `idle` in [`PerCpuData`].
const IDLE_OFFSET: u32 = 16;
/// Byte offset of `preempt_disable` in [`PerCpuData`].
const PREEMPT_OFFSET: u32 = 24;
/// Byte offset of `need_resched` in [`PerCpuData`].
const NEED_RESCHED_OFFSET: u32 = 28;
/// Byte offset of `kernel_stack` in [`PerCpuData`].
const KERNEL_STACK_OFFSET: u32 = 40;
/// Byte offset of the TSS pointer in [`PerCpuData`].
const TSS_PTR_OFFSET: u32 = 48;
/// Byte offset of the `previous` thread pointer in [`PerCpuData`].
const PREVIOUS_OFFSET: u32 = 56;

/// A `Sync` array of per-CPU values.
///
/// Only `T: Copy` is required: the array is initialised from one seed value and
/// each CPU installs its own entry before touching it. Entries are never moved,
/// so a pointer to one stays valid for the kernel lifetime.
pub struct PerCpu<T> {
    entries: [SyncUnsafeCell<T>; MAX_CPUS],
}

impl<T: Copy> PerCpu<T> {
    /// Create the array with the same seed value in every slot.
    pub const fn new(value: T) -> Self {
        Self {
            entries: [
                SyncUnsafeCell::new(value),
                SyncUnsafeCell::new(value),
                SyncUnsafeCell::new(value),
                SyncUnsafeCell::new(value),
                SyncUnsafeCell::new(value),
                SyncUnsafeCell::new(value),
                SyncUnsafeCell::new(value),
                SyncUnsafeCell::new(value),
            ],
        }
    }

    /// Borrow the entry belonging to `cpu`.
    ///
    /// The borrow is only sound while no other CPU writes this entry. Entries
    /// are installed once during that CPU's bring-up, so ordinary reads after
    /// bring-up are safe. Writers must go through [`PerCpu::write`].
    pub fn get(&self, cpu: u32) -> &T {
        let index = (cpu as usize).min(MAX_CPUS - 1);
        // SAFETY: `entries` has `MAX_CPUS` elements and `index` is in range;
        // the caller upholds the no-concurrent-writer contract documented
        // above.
        unsafe { &*self.entries[index].get() }
    }

    /// Borrow this CPU's entry.
    ///
    // The hot path reads the same record through GS-relative assembly; this
    // safe accessor exists for diagnostics and for tests that cannot use GS.
    #[allow(dead_code)]
    pub fn current(&self) -> &T {
        self.get(cpu_id())
    }

    /// Address of `cpu`'s slot, for installation as a GS base or an MSR.
    pub fn entry_ptr(&self, cpu: u32) -> *mut T {
        let index = (cpu as usize).min(MAX_CPUS - 1);
        self.entries[index].get()
    }

    /// Replace `cpu`'s entry.
    ///
    /// # Safety
    ///
    /// The caller must have exclusive access to the entry: it must either be
    /// the CPU itself during bring-up, or every other CPU must be prevented
    /// from reading it.
    pub unsafe fn write(&self, cpu: u32, value: T) {
        let index = (cpu as usize).min(MAX_CPUS - 1);
        // SAFETY: the caller guarantees exclusive access to this slot.
        unsafe { core::ptr::write(self.entries[index].get(), value) }
    }
}

/// Scheduler and architecture state owned by one CPU.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PerCpuData {
    /// Dense CPU index (0 = bootstrap processor).
    pub cpu_id: u32,
    /// Architectural APIC identifier.
    pub apic_id: u32,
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
    /// Address of this CPU's TSS, used to update `RSP0` on a context switch.
    pub tss: *mut Tss,
    /// Thread that switched away most recently; consumed by the incoming thread
    /// to mark the outgoing one safe to reap.
    pub previous: *mut Thread,
}

// SAFETY: the raw pointers refer to objects with kernel lifetime (threads are
// never freed and the per-CPU TSS array is static). Each CPU writes only its
// own record, and readers only read their own record through GS.
unsafe impl Send for PerCpuData {}

impl PerCpuData {
    /// An empty record, used as the seed for [`PERCPU`].
    const EMPTY: Self = Self {
        cpu_id: 0,
        apic_id: 0,
        current: core::ptr::null_mut(),
        idle: core::ptr::null_mut(),
        preempt_disable: 0,
        need_resched: 0,
        user_rsp: 0,
        kernel_stack: 0,
        tss: core::ptr::null_mut(),
        previous: core::ptr::null_mut(),
    };
}

// The inline assembly and the syscall stubs address these fields by offset.
const _: () = assert!(core::mem::offset_of!(PerCpuData, cpu_id) == CPU_ID_OFFSET as usize);
const _: () = assert!(core::mem::offset_of!(PerCpuData, apic_id) == APIC_ID_OFFSET as usize);
const _: () = assert!(core::mem::offset_of!(PerCpuData, current) == CURRENT_OFFSET as usize);
const _: () = assert!(core::mem::offset_of!(PerCpuData, idle) == IDLE_OFFSET as usize);
const _: () =
    assert!(core::mem::offset_of!(PerCpuData, preempt_disable) == PREEMPT_OFFSET as usize);
const _: () =
    assert!(core::mem::offset_of!(PerCpuData, need_resched) == NEED_RESCHED_OFFSET as usize);
const _: () =
    assert!(core::mem::offset_of!(PerCpuData, kernel_stack) == KERNEL_STACK_OFFSET as usize);
const _: () = assert!(core::mem::offset_of!(PerCpuData, tss) == TSS_PTR_OFFSET as usize);
const _: () = assert!(core::mem::offset_of!(PerCpuData, previous) == PREVIOUS_OFFSET as usize);

/// The per-CPU records, indexed by dense CPU number.
static PERCPU: PerCpu<PerCpuData> = PerCpu::new(PerCpuData::EMPTY);

/// Set once the calling CPU has installed its GS base.
static INITIALISED: AtomicBool = AtomicBool::new(false);

/// Install `index`'s record in `IA32_GS_BASE` and return its address.
///
/// Called once per CPU: by [`crate::sched::init`] for the bootstrap processor
/// and by the AP entry point for every application processor. Interrupts must
/// be disabled on that CPU.
///
/// # Safety
///
/// The caller must be the CPU identified by `index`, it must not already be
/// using another CPU's record, and no other CPU may write `index`'s entry
/// concurrently.
pub unsafe fn install(index: u32, apic_id: u32) -> bool {
    if index as usize >= MAX_CPUS {
        return false;
    }
    let record = PerCpuData {
        cpu_id: index,
        apic_id,
        current: core::ptr::null_mut(),
        idle: core::ptr::null_mut(),
        preempt_disable: 0,
        need_resched: 0,
        user_rsp: 0,
        kernel_stack: 0,
        tss: gdt::tss_ptr(index),
        previous: core::ptr::null_mut(),
    };
    // SAFETY: the caller owns this entry during bring-up.
    unsafe { PERCPU.write(index, record) };
    if PERCPU.get(index).cpu_id != index {
        return false;
    }
    let base = PERCPU.entry_ptr(index) as u64;
    cpu::wrmsr(IA32_GS_BASE, base);
    // Reserved for the future `swapgs`: zero means "no user GS base".
    cpu::wrmsr(IA32_KERNEL_GS_BASE, 0);
    INITIALISED.store(true, Ordering::Release);
    cpu_id() == index
}

/// Install the bootstrap processor's record as CPU 0.
///
/// Returns the dense CPU index (always [`BOOT_CPU`]).
pub fn init() -> u32 {
    let apic_id = cpu::id();
    // SAFETY: called once on the boot CPU before any per-CPU read. The APIC id
    // is only an informational field here; the dense index is fixed at zero.
    let _ = unsafe { install(BOOT_CPU, apic_id) };
    BOOT_CPU
}

/// Whether [`install`] has run on this CPU.
pub fn is_initialised() -> bool {
    INITIALISED.load(Ordering::Acquire)
}

/// The dense id of the current CPU, read from `GS:0`.
pub fn cpu_id() -> u32 {
    let value: u32;
    // SAFETY: `install` installed a `PerCpuData` record as the GS base, and the
    // field at offset zero is a `u32`. Before `install` the GS base is zero, so
    // this is only called from scheduler code after installation.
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

/// The current CPU's dense index, or the boot index before GS installation.
///
/// Code that can run during early boot (page-table self-tests, the heap's
/// magazine fast path) must not read `GS:` before [`install`], because the GS
/// base is still zero and address zero is not mapped.
pub fn cpu_index() -> u32 {
    if is_initialised() {
        cpu_id()
    } else {
        BOOT_CPU
    }
}

/// The architectural APIC id of the current CPU, read from `GS:4`.
pub fn apic_id() -> u32 {
    let value: u32;
    // SAFETY: as in `cpu_id`; offset 4 holds the APIC id.
    unsafe {
        core::arch::asm!(
            "mov {value:e}, dword ptr gs:[{offset}]",
            value = out(reg) value,
            offset = const APIC_ID_OFFSET,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

/// The APIC id recorded for `cpu`, or `None` for an unwritten slot.
pub fn apic_id_of(cpu: u32) -> Option<u32> {
    if cpu as usize >= MAX_CPUS {
        return None;
    }
    let record = PERCPU.get(cpu);
    if record.cpu_id == cpu {
        Some(record.apic_id)
    } else {
        None
    }
}

/// The current CPU's TSS pointer.
pub fn tss_ptr() -> *mut Tss {
    let value: u64;
    // SAFETY: offset 48 holds the TSS pointer installed by `install`.
    unsafe {
        core::arch::asm!(
            "mov {value}, qword ptr gs:[{offset}]",
            value = out(reg) value,
            offset = const TSS_PTR_OFFSET,
            options(nomem, nostack, preserves_flags),
        );
    }
    value as *mut Tss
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
#[cfg(feature = "selftest")]
pub fn kernel_stack() -> u64 {
    let value: u64;
    // SAFETY: offset 40 holds the `kernel_stack` field installed by `install`.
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

/// Record the outgoing thread before a context switch.
///
/// # Safety
///
/// `thread` must be the live thread that is about to switch away.
pub unsafe fn set_previous(thread: *mut Thread) {
    // SAFETY: the caller guarantees the pointer; this is the owning CPU's own
    // record and interrupts are disabled.
    unsafe {
        core::arch::asm!(
            "mov qword ptr gs:[{offset}], {value}",
            offset = const PREVIOUS_OFFSET,
            value = in(reg) thread,
            options(nostack, preserves_flags),
        );
    }
}

/// Take and clear the outgoing-thread pointer for this CPU.
pub fn take_previous() -> *mut Thread {
    let value: u64;
    // SAFETY: as in `set_previous`; the exchange returns the previous owner.
    unsafe {
        core::arch::asm!(
            "xchg qword ptr gs:[{offset}], {zero}",
            offset = const PREVIOUS_OFFSET,
            zero = inout(reg) 0u64 => value,
            options(nostack, preserves_flags),
        );
    }
    value as *mut Thread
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
    // SAFETY: a read-modify-write of this CPU's own counter. Interrupts on this
    // CPU are either disabled or the write is performed by the owning thread,
    // so no other context can observe a torn value.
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
