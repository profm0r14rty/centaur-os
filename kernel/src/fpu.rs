//! Per-thread FPU/XSAVE state.
//!
//! The kernel target is soft-float and never executes x87/SSE/AVX itself. This
//! module is the only place that touches the register file: it allocates a
//! thread's save area on the first FPU instruction (`#NM`), saves the outgoing
//! state on every context switch, and restores the incoming state eagerly.
//!
//! Lazy *allocation* is safe because it is observable through `CR0.TS`: a
//! thread without an area cannot execute an FPU instruction until the `#NM`
//! handler has built a valid, initialised area. Lazy *restoration* is not used;
//! the register file always belongs to the thread that is running.

use core::alloc::Layout;
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

use centaur_cpu::{FpuMode, FpuSupport};

use crate::thread::Thread;
use crate::{cpu, features, process, thread};

/// Saved FPU state owned by one thread.
pub struct FpuSlot {
    area: AtomicPtr<u8>,
}

impl FpuSlot {
    /// An empty slot. No memory is allocated until the thread uses the FPU.
    pub const fn new() -> Self {
        Self {
            area: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// The area pointer, or null when the thread has never used the FPU.
    pub fn pointer(&self) -> *mut u8 {
        self.area.load(Ordering::Acquire)
    }

    /// Allocate and initialise the area if it does not exist yet.
    ///
    /// Returns `false` when the heap allocation fails. The caller must not
    /// return to the faulting instruction in that case.
    pub fn ensure(&self) -> bool {
        if !self.area.load(Ordering::Acquire).is_null() {
            return true;
        }
        let Some(support) = features::fpu() else {
            return false;
        };
        let Ok(layout) = Layout::from_size_align(support.area_size, 64) else {
            return false;
        };
        // SAFETY: `layout` has a non-zero size (512 bytes at minimum).
        let pointer = unsafe { alloc::alloc::alloc_zeroed(layout) };
        if pointer.is_null() {
            return false;
        }
        initialize_area(pointer, support);
        if self
            .area
            .compare_exchange(
                ptr::null_mut(),
                pointer,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            // Another context won the race (it cannot happen for a running
            // thread, but leaking would be worse than freeing the loser).
            // SAFETY: `pointer` came from `alloc_zeroed` with this layout and
            // was never published.
            unsafe { alloc::alloc::dealloc(pointer, layout) };
            return true;
        }
        true
    }

    /// Free the area. Called once, when the owning `Thread` is dropped.
    pub fn free(&self) {
        let pointer = self.area.swap(ptr::null_mut(), Ordering::AcqRel);
        if pointer.is_null() {
            return;
        }
        let Some(support) = features::fpu() else {
            return;
        };
        if let Ok(layout) = Layout::from_size_align(support.area_size, 64) {
            // SAFETY: `pointer` was allocated with exactly this layout by
            // `ensure`, and swapping it out guarantees a single free.
            unsafe { alloc::alloc::dealloc(pointer, layout) };
        }
    }
}

impl Default for FpuSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// Write the architectural initial state into a freshly allocated area.
fn initialize_area(pointer: *mut u8, support: FpuSupport) {
    // SAFETY: `pointer` points at a zeroed allocation of `support.area_size`
    // bytes, which is at least 512. The offsets are the architectural FXSAVE
    // layout: FCW=0, FSW=2, FTW=4, FOP=6, MXCSR=24, MXCSR_MASK=28. The XSAVE
    // header starts at 512 (XSTATE_BV=512, XCOMP_BV=520).
    unsafe {
        ptr::write_unaligned(pointer.cast::<u16>(), 0x037F); // x87 control word
        let mxcsr = pointer.add(24).cast::<u32>();
        ptr::write_unaligned(mxcsr, 0x1F80);
        ptr::write_unaligned(pointer.add(28).cast::<u32>(), support.mxcsr_mask);
        if support.area_size > 512 {
            ptr::write_unaligned(pointer.add(512).cast::<u64>(), 0);
            ptr::write_unaligned(pointer.add(520).cast::<u64>(), 0);
        }
    }
}

/// Save `thread`'s live FPU state into its area.
pub fn save(thread: &Thread) {
    let pointer = thread.fpu.pointer();
    if pointer.is_null() {
        return;
    }
    let Some(support) = features::fpu() else {
        return;
    };
    // XSAVE/FXSAVE are FPU instructions and raise #NM while CR0.TS is set. A
    // thread that owns an area normally runs with TS clear, but clearing it
    // here makes the save path independent of how the thread was entered.
    cpu::clear_ts();
    let mask = support.save_mask();
    match support.mode {
        FpuMode::Fxsave => {
            // SAFETY: `pointer` is a live, 64-byte-aligned FXSAVE area owned by
            // this thread. FXSAVE does not fault.
            unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) pointer, options(nostack)) };
        }
        FpuMode::Xsave | FpuMode::Xsaveopt | FpuMode::Xsavec => {
            // SAFETY: the area is sized for XCR0 and 64-byte aligned; the mask
            // is exactly XCR0. The selected instruction was validated at boot.
            unsafe {
                match support.mode {
                    FpuMode::Xsavec => core::arch::asm!(
                        "xsavec64 [{}]",
                        in(reg) pointer,
                        in("eax") mask as u32,
                        in("edx") (mask >> 32) as u32,
                        options(nostack),
                    ),
                    FpuMode::Xsaveopt => core::arch::asm!(
                        "xsaveopt64 [{}]",
                        in(reg) pointer,
                        in("eax") mask as u32,
                        in("edx") (mask >> 32) as u32,
                        options(nostack),
                    ),
                    _ => core::arch::asm!(
                        "xsave64 [{}]",
                        in(reg) pointer,
                        in("eax") mask as u32,
                        in("edx") (mask >> 32) as u32,
                        options(nostack),
                    ),
                }
            }
        }
    }
}

/// Restore `thread`'s state and make the FPU usable on this CPU.
pub fn restore(thread: &Thread) {
    let pointer = thread.fpu.pointer();
    if pointer.is_null() {
        return;
    }
    let Some(support) = features::fpu() else {
        return;
    };
    // XRSTOR/FXRSTOR raise #NM while CR0.TS is set, so clear it first. The
    // #NM handler arrives here with TS still set from the first-use trap.
    cpu::clear_ts();
    let mask = support.save_mask();
    match support.mode {
        FpuMode::Fxsave => {
            // SAFETY: `pointer` is this thread's initialised FXSAVE area.
            unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) pointer, options(nostack)) };
        }
        FpuMode::Xsave | FpuMode::Xsaveopt | FpuMode::Xsavec => {
            // SAFETY: as in `save`; XRSTOR reads exactly the components in the
            // mask, all of which are present in the allocated area.
            unsafe {
                core::arch::asm!(
                    "xrstor64 [{}]",
                    in(reg) pointer,
                    in("eax") mask as u32,
                    in("edx") (mask >> 32) as u32,
                    options(nostack),
                );
            }
        }
    }
}

/// Handle `#NM` for the faulting user thread.
///
/// Returns `true` when the instruction can be retried, `false` when the caller
/// must treat the fault as unrecoverable. A ring-0 `#NM` is always a kernel bug;
/// the kernel target is soft-float and must never execute FPU code.
pub fn handle_nm() -> bool {
    let current = thread::current();
    if current.is_null() {
        return false;
    }
    // SAFETY: the per-CPU current pointer names a live thread.
    let current_ref = unsafe { &*current };
    if !current_ref.fpu.ensure() {
        // A user thread cannot make progress without state. Terminate the
        // process with ENOMEM rather than retrying a fault forever.
        process::exit_current(-(centaur_abi::Error::Enomem as i32));
    }
    restore(current_ref);
    true
}

/// Prepare the FPU for the first instruction of a new thread.
///
/// Called by the scheduler with interrupts disabled, after the outgoing
/// thread's state has been saved and before the stack switch.
pub fn switch_to(thread: &Thread) {
    if thread.fpu.pointer().is_null() {
        // No FPU instruction has run in this thread. `#NM` will allocate its
        // area on first use; until then the stale live state must be unusable.
        cpu::set_ts();
    } else {
        restore(thread);
    }
}
