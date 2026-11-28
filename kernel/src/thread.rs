//! Kernel threads and the low-level context switch.
//!
//! # Context switch
//!
//! [`switch_to`] is the only place where a thread's register state is saved and
//! another thread's state is restored. It is a cooperative switch: the caller
//! passes a pointer to the outgoing thread's `saved_rsp` field and the incoming
//! thread's saved stack pointer. Preemptive scheduling uses the same routine
//! from inside the timer interrupt; the interrupted thread's trap frame simply
//! stays on its kernel stack below the switch frame and is resumed later.
//!
//! ## Saved stack layout
//!
//! `switch_to` pushes six callee-saved registers, stores `RSP`, loads the new
//! `RSP`, pops the same six registers, and returns into the new thread:
//!
//! ```text
//!         higher addresses
//!     +--------------------+
//!     | return address     |  <- RSP + 48 (popped by `ret`)
//!     | saved RBX          |  <- RSP + 40
//!     | saved RBP          |  <- RSP + 32
//!     | saved R12          |  <- RSP + 24
//!     | saved R13          |  <- RSP + 16
//!     | saved R14          |  <- RSP + 8
//!  RSP| saved R15          |  <- saved_rsp
//!     +--------------------+
//!         lower addresses
//! ```
//!
//! A brand-new thread never executes a save. Its stack is prepared so that the
//! first `ret` lands in [`centaur_thread_start`](thread_start), with `R12`
//! holding the entry address. The trampoline clears `RBP`, enables interrupts
//! (a switch always happens with them disabled), and calls the entry. If the
//! entry returns, the trampoline calls [`centaur_thread_exit`], which never
//! returns.
//!
//! ## FPU/XSAVE
//!
//! Every thread reserves a 4 KiB, 64-byte-aligned [`FpuArea`]. Phase 4 does not
//! save or restore it: kernel threads use no floating point, and the compiler
//! does not emit SSE for the kernel target. The area exists so that the later
//! `XSAVE`/`XRSTOR` work does not have to re-lay-out [`Thread`].

use alloc::string::String;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

use centaur_sched::{Class, CpuSet};

use crate::mm::stack::Stack;
use crate::process::Process;
use crate::{percpu, sched};

/// Number of 8-byte slots in the initial switch frame.
const INITIAL_FRAME_SLOTS: u64 = 7;
/// Number of 8-byte slots in the ring-3 entry frame: six callee-saved
/// registers, the `user_entry` return address, and the five-slot `iretq` frame.
const USER_FRAME_SLOTS: u64 = 6 + 1 + 5;
/// User code selector (`0x20 | 3`).
const USER_CODE_SELECTOR: u64 = 0x23;
/// User data selector (`0x18 | 3`).
const USER_DATA_SELECTOR: u64 = 0x1B;
/// Initial user RFLAGS: the reserved bit plus `IF`.
const USER_RFLAGS: u64 = 0x202;
/// Size of the reserved FXSAVE/XSAVE area per thread.
///
/// The area is unused until the FPU context-switch work lands. Keeping it at a
/// few hundred bytes means a `Thread` still fits a small slab class, so the
/// 10k-thread stress does not churn 4 KiB large allocations and fragment the
/// heap. The future XSAVE implementation must grow this, ideally by allocating
/// the save area separately.
pub const FPU_AREA_SIZE: usize = 512;

/// Lifecycle state of a thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadState {
    /// Ready to run, waiting in the run queue.
    Runnable,
    /// Currently executing on a CPU.
    Running,
    /// Waiting for an event, a timer, or a lock.
    Blocked,
    /// Exited; its stack is abandoned and it is never selected again.
    Dead,
}

/// Bit set by a waker that could not transition `Blocked` to `Runnable`.
pub const WAKE_BIT: u8 = 0x10;
/// Mask for the lifecycle state in the atomic word.
pub const STATE_MASK: u8 = 0x0F;

/// Result of a wake request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeResult {
    /// The thread was blocked; it is now runnable and must be queued.
    Enqueued,
    /// The thread has not blocked yet; it will observe the pending bit.
    Pending,
    /// The thread has exited.
    Dead,
}

impl ThreadState {
    /// Decode the atomic representation.
    pub const fn from_u8(value: u8) -> Self {
        match value {
            0 => ThreadState::Runnable,
            1 => ThreadState::Running,
            2 => ThreadState::Blocked,
            _ => ThreadState::Dead,
        }
    }
}

/// Reserved, 64-byte-aligned FPU/XSAVE storage.
#[repr(C, align(64))]
pub struct FpuArea {
    /// Raw save area. Unused in Phase 4.
    pub bytes: [u8; FPU_AREA_SIZE],
}

impl FpuArea {
    /// An all-zero area.
    pub const fn new() -> Self {
        Self {
            bytes: [0; FPU_AREA_SIZE],
        }
    }
}

impl Default for FpuArea {
    fn default() -> Self {
        Self::new()
    }
}

/// One kernel thread.
pub struct Thread {
    /// Stable identifier, unique for the lifetime of the kernel.
    pub id: u64,
    /// Current lifecycle state plus a pending-wake bit.
    ///
    /// The low nibble is [`ThreadState`]; bit 4 is set by a waker that arrived
    /// while the thread was still runnable, so the blocker can cancel the
    /// sleep instead of losing the wake. See [`Thread::try_block`].
    pub state: AtomicU8,
    /// Whether the thread is currently linked in a run queue.
    pub on_queue: AtomicBool,
    /// Set by the incoming thread after this thread has switched away.
    ///
    /// Only then may its kernel stack be unmapped and its object dropped.
    pub switched_out: AtomicBool,
    /// CPU affinity mask. Only written while the thread is not running.
    pub affinity: AtomicU64,
    /// CPU that ran the thread most recently, for wake placement.
    pub last_cpu: AtomicU32,
    /// Human-readable name.
    pub name: String,
    /// Guarded kernel stack.
    pub stack: Stack,
    /// Saved `RSP` while the thread is not running.
    pub saved_rsp: u64,
    /// Owning process, or null for a kernel thread. The process owns the user
    /// address space this thread runs in.
    pub process: *mut Process,
    /// Reserved FPU/XSAVE state. Not touched until the XSAVE work lands.
    // The field is deliberately kept in the object so the layout is stable.
    #[allow(dead_code)]
    pub fpu: FpuArea,
    /// Scheduling class.
    pub class: Class,
    /// Ticks left in the current time slice.
    pub slice: u32,
    /// Ticks spent runnable without being selected (for aging).
    pub waited: u32,
    /// Total ticks this thread has run.
    pub run_ticks: u64,
}

// SAFETY: a `Thread` is only ever touched through the scheduler's interrupt-safe
// lock or the per-CPU record of the CPU that currently owns it, and there is a
// single CPU. `process` points at a `Process` owned by the (locked) registry.
unsafe impl Send for Thread {}
// SAFETY: see the `Send` impl above; access is serialised by the scheduler lock.
unsafe impl Sync for Thread {}

impl Thread {
    /// Build a thread around an already allocated stack.
    pub fn new(
        id: u64,
        name: String,
        stack: Stack,
        entry: extern "C" fn() -> !,
        class: Class,
    ) -> Self {
        let mut thread = Self {
            id,
            state: AtomicU8::new(ThreadState::Runnable as u8),
            on_queue: AtomicBool::new(false),
            switched_out: AtomicBool::new(false),
            affinity: AtomicU64::new(u64::MAX),
            last_cpu: AtomicU32::new(0),
            name,
            stack,
            saved_rsp: 0,
            process: core::ptr::null_mut(),
            fpu: FpuArea::new(),
            class,
            slice: centaur_sched::slice_for(class),
            waited: 0,
            run_ticks: 0,
        };
        thread.saved_rsp = prepare_initial_stack(&thread.stack, entry);
        thread
    }

    /// Build a thread that enters user mode for `process` on its first run.
    ///
    /// `entry_rip` is the user instruction pointer and `user_rsp` the initial
    /// user stack pointer, both in `process`'s address space.
    pub fn new_user(
        id: u64,
        name: String,
        stack: Stack,
        process: *mut Process,
        entry_rip: u64,
        user_rsp: u64,
        class: Class,
    ) -> Self {
        let mut thread = Self {
            id,
            state: AtomicU8::new(ThreadState::Runnable as u8),
            on_queue: AtomicBool::new(false),
            switched_out: AtomicBool::new(false),
            affinity: AtomicU64::new(u64::MAX),
            last_cpu: AtomicU32::new(0),
            name,
            stack,
            saved_rsp: 0,
            process,
            fpu: FpuArea::new(),
            class,
            slice: centaur_sched::slice_for(class),
            waited: 0,
            run_ticks: 0,
        };
        thread.saved_rsp = prepare_user_stack(&thread.stack, entry_rip, user_rsp);
        thread
    }

    /// Physical `CR3` root this thread must run with.
    pub fn cr3(&self) -> u64 {
        if self.process.is_null() {
            crate::mm::paging::root().get()
        } else {
            // SAFETY: `process` points at a `Process` boxed in the process
            // registry, which is never moved or freed while a thread references
            // it (a thread is always reparented or reaped before its process is
            // dropped).
            unsafe { (*self.process).address_space.root().get() }
        }
    }

    /// Top of the kernel stack, used for `TSS.RSP0`.
    pub fn stack_top(&self) -> u64 {
        self.stack.top
    }

    /// Current lifecycle state (without the pending-wake bit).
    pub fn state(&self) -> ThreadState {
        ThreadState::from_u8(self.state.load(Ordering::Acquire) & STATE_MASK)
    }

    /// Publish a new lifecycle state, preserving a pending wake.
    pub fn set_state(&self, state: ThreadState) {
        loop {
            let old = self.state.load(Ordering::Acquire);
            let next = (old & !STATE_MASK) | state as u8;
            if self
                .state
                .compare_exchange(old, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
    }

    /// Mark the thread as running and drop any stale pending wake.
    pub fn begin_run(&self) {
        self.state
            .store(ThreadState::Running as u8, Ordering::Release);
    }

    /// Try to enter the blocked state.
    ///
    /// Returns `false` when a wake arrived first; the bit is cleared and the
    /// caller must not sleep. Returns `true` with the state set to `Blocked`.
    pub fn try_block(&self) -> bool {
        loop {
            let old = self.state.load(Ordering::Acquire);
            if old & WAKE_BIT != 0 {
                let _ = self.state.compare_exchange(
                    old,
                    old & !WAKE_BIT,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                return false;
            }
            match self.state.compare_exchange(
                old,
                (old & !STATE_MASK) | ThreadState::Blocked as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(_) => continue,
            }
        }
    }

    /// Publish a wake request.
    pub fn wake_request(&self) -> WakeResult {
        loop {
            let old = self.state.load(Ordering::Acquire);
            let base = old & STATE_MASK;
            if base == ThreadState::Dead as u8 {
                return WakeResult::Dead;
            }
            if old & WAKE_BIT != 0 {
                // Defensive: a blocked thread must never carry the bit, but if
                // an interleaving produced it, treat it as a real wake rather
                // than leaving the thread asleep forever.
                if base == ThreadState::Blocked as u8 {
                    if self
                        .state
                        .compare_exchange(
                            old,
                            (old & !WAKE_BIT) | ThreadState::Runnable as u8,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return WakeResult::Enqueued;
                    }
                    continue;
                }
                return WakeResult::Pending;
            }
            if base == ThreadState::Blocked as u8 {
                if self
                    .state
                    .compare_exchange(
                        old,
                        (old & !STATE_MASK) | ThreadState::Runnable as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    return WakeResult::Enqueued;
                }
            } else if self
                .state
                .compare_exchange(old, old | WAKE_BIT, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return WakeResult::Pending;
            }
        }
    }

    /// The thread's CPU affinity mask.
    pub fn affinity(&self) -> CpuSet {
        CpuSet::from_mask(self.affinity.load(Ordering::Acquire))
    }

    /// Replace the CPU affinity mask.
    pub fn set_affinity(&self, mask: CpuSet) {
        self.affinity.store(mask.mask(), Ordering::Release);
    }
}

/// The currently running thread, or null before the scheduler starts.
pub fn current() -> *mut Thread {
    percpu::current()
}

/// The id of the currently running thread, or `0` before the scheduler starts.
pub fn current_id() -> u64 {
    let pointer = current();
    if pointer.is_null() {
        0
    } else {
        // SAFETY: the scheduler only installs live `Thread` pointers in the
        // per-CPU record.
        unsafe { (*pointer).id }
    }
}

/// Exit the current thread.
///
/// The thread is marked dead and the scheduler switches away permanently. Its
/// stack and `Thread` object are intentionally leaked: the stack is still in
/// use while the switch executes, and kernel threads are few.
pub fn exit_current() -> ! {
    sched::exit_current()
}

/// Build the initial switch frame on a fresh stack and return its `RSP`.
///
/// The frame layout is documented in the module header. `R12` receives the
/// entry address for the trampoline, and the return slot points at the
/// trampoline.
fn prepare_initial_stack(stack: &Stack, entry: extern "C" fn() -> !) -> u64 {
    let frame = stack.top - INITIAL_FRAME_SLOTS * 8;
    let slots = frame as *mut u64;
    // SAFETY: `stack` is a mapped, exclusively owned thread stack. The seven
    // slots lie inside the top page and are 8-byte aligned because both the
    // stack top and the slot count are 8-byte aligned.
    unsafe {
        core::ptr::write_volatile(slots.add(0), 0); // R15
        core::ptr::write_volatile(slots.add(1), 0); // R14
        core::ptr::write_volatile(slots.add(2), 0); // R13
        core::ptr::write_volatile(slots.add(3), entry as *const () as u64); // R12
        core::ptr::write_volatile(slots.add(4), 0); // RBP
        core::ptr::write_volatile(slots.add(5), 0); // RBX
        core::ptr::write_volatile(slots.add(6), thread_start as *const () as u64);
        // return
    }
    frame
}

/// Build the initial kernel stack frame that enters ring 3 on the first run.
///
/// `switch_to` pops six callee-saved registers and `ret`s into [`user_entry`],
/// which `swapgs` and `iretq`s. The frame therefore holds six dummy slots, the
/// `user_entry` address, then the `iretq` frame (RIP, CS, RFLAGS, RSP, SS).
fn prepare_user_stack(stack: &Stack, entry_rip: u64, user_rsp: u64) -> u64 {
    let frame = stack.top - USER_FRAME_SLOTS * 8;
    let slots = frame as *mut u64;
    // SAFETY: `stack` is a mapped, exclusively owned thread stack, and the
    // twelve slots lie just below its page-aligned top, so they are mapped and
    // 8-byte aligned.
    unsafe {
        core::ptr::write_volatile(slots.add(0), 0); // R15
        core::ptr::write_volatile(slots.add(1), 0); // R14
        core::ptr::write_volatile(slots.add(2), 0); // R13
        core::ptr::write_volatile(slots.add(3), 0); // R12
        core::ptr::write_volatile(slots.add(4), 0); // RBP
        core::ptr::write_volatile(slots.add(5), 0); // RBX
        core::ptr::write_volatile(slots.add(6), user_entry as *const () as u64); // return
        core::ptr::write_volatile(slots.add(7), entry_rip);
        core::ptr::write_volatile(slots.add(8), USER_CODE_SELECTOR);
        core::ptr::write_volatile(slots.add(9), USER_RFLAGS);
        core::ptr::write_volatile(slots.add(10), user_rsp);
        core::ptr::write_volatile(slots.add(11), USER_DATA_SELECTOR);
    }
    frame
}

extern "C" {
    /// Assembly trampoline entered on a thread's first run.
    fn thread_start();
    /// Assembly trampoline that `swapgs` and `iretq`s into ring 3.
    fn user_entry();
}

core::arch::global_asm!(
    ".section .text",
    ".global thread_start",
    "thread_start:",
    "    xor ebp, ebp",
    // A switch always leaves IF clear. A new thread must run with interrupts
    // enabled or it can never be preempted or woken.
    "    sti",
    "    call centaur_thread_start",
    "    call r12",
    "    call centaur_thread_exit",
    "    ud2",
    // First entry to ring 3: `switch_to` has restored the callee-saved registers
    // and `ret`ed here. The stack holds the five-slot iretq frame prepared by
    // `prepare_user_stack`. Swap GS back to the user base and drop into ring 3.
    ".global user_entry",
    "user_entry:",
    "    swapgs",
    "    iretq",
);

/// Rust half of the trampoline tail.
#[no_mangle]
pub extern "C" fn centaur_thread_exit() -> ! {
    exit_current()
}

// Register/stack contract:
//   RDI = address of the outgoing thread's `saved_rsp` field.
//   RSI = incoming thread's saved `RSP`.
// Pushes RBX, RBP, R12-R15, stores RSP through RDI, loads RSP from RSI, pops the
// same registers, and returns into the incoming thread. All other registers are
// caller-saved and are not preserved by design.
#[unsafe(naked)]
unsafe extern "C" fn switch_to(_old_rsp: *mut u64, _new_rsp: u64) {
    core::arch::naked_asm!(
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov qword ptr [rdi], rsp",
        "mov rsp, rsi",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "ret",
    );
}

/// Save the current thread and restore `next`.
///
/// # Safety
///
/// Interrupts must be disabled. `old_rsp` must point at the live `saved_rsp`
/// field of the running thread and `next_rsp` must be a stack prepared by
/// [`Thread::new`] or by a previous `switch_to`. The two must belong to
/// different threads: switching to the current thread corrupts its stack.
pub unsafe fn switch(old_rsp: *mut u64, next_rsp: u64) {
    debug_assert!(!old_rsp.is_null());
    debug_assert!(next_rsp != 0);
    // SAFETY: the caller guarantees the stack and pointer contracts above.
    unsafe { switch_to(old_rsp, next_rsp) }
}
