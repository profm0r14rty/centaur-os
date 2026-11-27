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

use centaur_sched::Class;

use crate::mm::address_space::AddressSpace;
use crate::mm::stack::Stack;
use crate::{percpu, sched};

/// Number of 8-byte slots in the initial switch frame.
const INITIAL_FRAME_SLOTS: u64 = 7;
/// Size of the reserved FXSAVE/XSAVE area per thread.
pub const FPU_AREA_SIZE: usize = 4096;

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

impl ThreadState {
    /// Return `true` when the thread may be selected by the scheduler.
    pub const fn is_runnable(self) -> bool {
        matches!(self, ThreadState::Runnable | ThreadState::Running)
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
    /// Current lifecycle state.
    pub state: ThreadState,
    /// Human-readable name.
    pub name: String,
    /// Guarded kernel stack.
    pub stack: Stack,
    /// Saved `RSP` while the thread is not running.
    pub saved_rsp: u64,
    /// Optional user address space owned by this thread.
    pub address_space: Option<AddressSpace>,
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
            state: ThreadState::Runnable,
            name,
            stack,
            saved_rsp: 0,
            address_space: None,
            fpu: FpuArea::new(),
            class,
            slice: centaur_sched::slice_for(class),
            waited: 0,
            run_ticks: 0,
        };
        thread.saved_rsp = prepare_initial_stack(&thread.stack, entry);
        thread
    }

    /// Physical `CR3` root this thread must run with.
    pub fn cr3(&self) -> u64 {
        match &self.address_space {
            Some(space) => space.root().get(),
            None => crate::mm::paging::root().get(),
        }
    }

    /// Top of the kernel stack, used for `TSS.RSP0`.
    pub fn stack_top(&self) -> u64 {
        self.stack.top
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

extern "C" {
    /// Assembly trampoline entered on a thread's first run.
    fn thread_start();
}

core::arch::global_asm!(
    ".section .text",
    ".global thread_start",
    "thread_start:",
    "    xor ebp, ebp",
    // A switch always leaves IF clear. A new thread must run with interrupts
    // enabled or it can never be preempted or woken.
    "    sti",
    "    call r12",
    "    call centaur_thread_exit",
    "    ud2",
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
