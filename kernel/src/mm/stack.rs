//! Guarded kernel stacks.
//!
//! Every stack is carved from [`KSTACK_BASE`](super::paging::KSTACK_BASE) as an
//! unmapped guard page followed by `N` mapped pages. The guard is directly
//! below the stack because x86 stacks grow downwards. An overflow therefore
//! hits an unmapped page instead of silently corrupting the neighbouring stack.
//!
//! The Interrupt Stack Table needs one stack per critical exception. `#PF` gets
//! IST4 as well as `#DF`/NMI/`#MC`; that makes a ring-0 stack overflow
//! deliverable even though the faulting stack itself is unusable.
//!
//! The guard ranges are recorded in a small lock-protected table. It is written
//! only at boot, before interrupts are enabled.

use core::sync::atomic::{AtomicU64, Ordering};

use centaur_lock::IrqSpinLock;
use centaur_log::info;
use centaur_mm::paging::{PageTable, Permissions};
use centaur_mm::{VirtAddr, PAGE_SIZE};

#[cfg(feature = "qtest-stack-overflow")]
use crate::cpu;
use crate::mm::frame;
use crate::mm::paging::KernelFrames;

/// Maximum number of guarded stacks recorded.
///
/// Eight CPUs use four IST stacks each, every thread has one, and the
/// self-tests allocate a few more. The table is deliberately generous so a
/// boot-time overflow can never silently lose a guard range.
const MAX_GUARDS: usize = 512;
/// Bootstrap stack size (also the initial RSP0 stack). Large enough for the
/// heap's 32 KiB run bitmap to be constructed on the stack during init.
const BOOT_STACK_SIZE: u64 = 128 * 1024;
/// IST stack size.
pub const IST_STACK_SIZE: u64 = 16 * 1024;

/// A stack with a guard page below it.
#[derive(Clone, Copy, Debug)]
pub struct Stack {
    /// First mapped byte.
    pub base: u64,
    /// Exclusive top (the initial `RSP`).
    pub top: u64,
    /// The unmapped guard page.
    pub guard: u64,
}

/// One recorded guard range.
#[derive(Clone, Copy, Debug, Default)]
struct Guard {
    start: u64,
    end: u64,
}

#[derive(Clone, Copy)]
struct GuardTable {
    entries: [Guard; MAX_GUARDS],
    count: usize,
}

static GUARDS: IrqSpinLock<GuardTable> = IrqSpinLock::new(GuardTable {
    entries: [Guard { start: 0, end: 0 }; MAX_GUARDS],
    count: 0,
});

/// Next unused virtual address in the stack region.
static NEXT: AtomicU64 = AtomicU64::new(super::paging::KSTACK_BASE);
/// Bootstrap stack top.
static BOOT_TOP: AtomicU64 = AtomicU64::new(0);
/// IST tops per CPU, indexed 1..=4. Slot 0 is unused.
static IST_TOPS: [[AtomicU64; 5]; crate::percpu::MAX_CPUS] =
    [const { [const { AtomicU64::new(0) }; 5] }; crate::percpu::MAX_CPUS];
/// Set once [`init`] has run.
static INITIALISED: AtomicU64 = AtomicU64::new(0);
/// Number of [`free`] calls and successful unmaps (diagnostics).
static FREE_CALLS: AtomicU64 = AtomicU64::new(0);
static FREE_OK: AtomicU64 = AtomicU64::new(0);

/// A stack table built by [`init`].
pub struct BootStacks {
    /// Top of the bootstrap stack.
    pub boot_top: u64,
}

/// Allocate the bootstrap stack and the four IST stacks before the CR3 switch.
pub fn init(table: &mut PageTable<KernelFrames>) -> Option<BootStacks> {
    if INITIALISED.swap(1, Ordering::AcqRel) != 0 {
        return None;
    }
    let boot = allocate(table, BOOT_STACK_SIZE)?;
    BOOT_TOP.store(boot.top, Ordering::Release);
    // IST stacks for the bootstrap processor are allocated before the switch to
    // the kernel page tables; AP stacks are allocated later by `alloc_ist`.
    allocate_ist(table, 0)?;
    info!(
        target: "stack",
        "stacks: boot {} KiB + IST1-4 {} KiB each, all with guard pages",
        BOOT_STACK_SIZE / 1024,
        IST_STACK_SIZE / 1024,
    );
    Some(BootStacks { boot_top: boot.top })
}

/// Allocate a guarded stack after the page tables are active.
pub fn alloc(size: u64) -> Option<Stack> {
    let size = align_up(size.max(PAGE_SIZE))?;
    let guard = NEXT.fetch_add(size.checked_add(PAGE_SIZE)?, Ordering::AcqRel);
    let base = guard.checked_add(PAGE_SIZE)?;
    let top = base.checked_add(size)?;
    let pages = size / PAGE_SIZE;
    for page in 0..pages {
        let physical = frame::alloc_frame()?;
        super::paging::map(
            VirtAddr::try_new(base + page * PAGE_SIZE)?,
            physical,
            Permissions::kernel_data(),
        )
        .ok()?;
    }
    record_guard(guard, guard + PAGE_SIZE);
    Some(Stack { base, top, guard })
}

/// Free a stack allocated by [`alloc()`].
///
/// Unmaps the body, invalidates every CPU's TLB once, returns the frames, and
/// forgets the guard range. The bootstrap and IST stacks are never freed.
#[allow(dead_code)] // stack reclamation is deferred until the lookup race is closed
pub fn free(stack: Stack) {
    FREE_CALLS.fetch_add(1, Ordering::Relaxed);
    let pages = ((stack.top - stack.base) / PAGE_SIZE) as usize;
    if let Some(base) = VirtAddr::try_new(stack.base) {
        if super::paging::unmap_pages_local(base, pages).is_ok() {
            FREE_OK.fetch_add(1, Ordering::Relaxed);
            remove_guard(stack.guard);
        }
    }
}

/// `(free calls, successful frees)` for the stress diagnostics.
#[cfg_attr(not(feature = "qtest-stress"), allow(dead_code))]
pub fn free_stats() -> (u64, u64) {
    (
        FREE_CALLS.load(Ordering::Relaxed),
        FREE_OK.load(Ordering::Relaxed),
    )
}

/// Top of the bootstrap stack.
pub fn boot_top() -> u64 {
    BOOT_TOP.load(Ordering::Acquire)
}

/// Allocate the four IST stacks for `cpu` after the page tables are active.
///
/// Application processors call this from their bring-up path. Returns `false`
/// when a stack cannot be mapped; the caller must then leave interrupts
/// disabled and report the CPU as offline.
pub fn alloc_ist(cpu: usize) -> bool {
    if cpu >= crate::percpu::MAX_CPUS {
        return false;
    }
    for entry in IST_TOPS[cpu].iter().skip(1) {
        let Some(stack) = alloc(IST_STACK_SIZE) else {
            return false;
        };
        entry.store(stack.top, Ordering::Release);
    }
    true
}

/// Top of `cpu`'s IST stack (`index` is 1-based).
pub fn ist_top(cpu: usize, index: usize) -> u64 {
    IST_TOPS
        .get(cpu)
        .and_then(|tops| tops.get(index))
        .map(|top| top.load(Ordering::Acquire))
        .unwrap_or(0)
}

/// Return `true` when `address` is one of the recorded guard pages.
pub fn is_guard(address: u64) -> bool {
    let table = GUARDS.lock();
    table.entries[..table.count]
        .iter()
        .any(|guard| address >= guard.start && address < guard.end)
}

/// Run the stack-guard self-test. Returns `true` when a fresh stack has a
/// mapped body and an unmapped guard page.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let Some(stack) = alloc(IST_STACK_SIZE) else {
        return false;
    };
    let body_mapped = super::paging::translate(VirtAddr::try_new(stack.base).unwrap()).is_some();
    let guard_unmapped =
        super::paging::translate(VirtAddr::try_new(stack.guard).unwrap()).is_none();
    let recorded = is_guard(stack.guard + 1);
    let passed = body_mapped && guard_unmapped && recorded;
    if passed {
        crate::kqtest!(
            "QTEST: stacks ok base={:#x} guard={:#x}",
            stack.base,
            stack.guard
        );
    }
    passed
}

/// Deliberately overflow a kernel stack for the qtest build.
///
/// The recursion writes a 4 KiB frame each time. The first write into the guard
/// page raises `#PF`; with IST4 the handler can report it even though the
/// interrupted stack is unusable.
#[cfg(feature = "qtest-stack-overflow")]
pub fn trigger_overflow() -> ! {
    let Some(stack) = alloc(IST_STACK_SIZE) else {
        crate::kqtest!("QTEST: stack overflow setup failed");
        cpu::isa_debug_exit(cpu::QTEST_STACK_OVERFLOW);
        cpu::halt_loop();
    };
    crate::kqtest!(
        "QTEST: stack overflow triggering base={:#x} guard={:#x}",
        stack.base,
        stack.guard
    );
    // SAFETY: `stack.top` is mapped RW+NX and belongs exclusively to this call;
    // the entry never returns, so the current stack is abandoned.
    unsafe { run_on_stack(stack.top, overflow_entry) }
}

#[cfg(feature = "qtest-stack-overflow")]
extern "C" fn overflow_entry() -> ! {
    consume_stack(0);
    crate::kqtest!("QTEST: stack overflow not reached");
    cpu::halt_loop();
}

#[cfg(feature = "qtest-stack-overflow")]
#[inline(never)]
fn consume_stack(depth: u32) -> u32 {
    let mut buffer = [0u8; 4096];
    buffer[0] = depth as u8;
    core::hint::black_box(&mut buffer);
    if core::hint::black_box(depth) == u32::MAX {
        return 0;
    }
    consume_stack(depth.wrapping_add(1)).wrapping_add(u32::from(buffer[0]))
}

// Register/stack contract:
//   RDI = new stack top (16-byte aligned), RSI = entry address.
// Enters `RSI` with RSP = top - 8 (SysV alignment) and a zero return address.
#[cfg(feature = "qtest-stack-overflow")]
#[unsafe(naked)]
unsafe extern "C" fn centaur_run_on_stack(_top: u64, _entry: extern "C" fn() -> !) -> ! {
    core::arch::naked_asm!(
        "sub rdi, 8",
        "mov rsp, rdi",
        "mov qword ptr [rsp], 0",
        "xor rbp, rbp",
        "jmp rsi",
    );
}

/// Switch to `stack_top` and enter `entry`.
///
/// # Safety
///
/// `stack_top` must be the top of a mapped, exclusively owned stack and `entry`
/// must never return to the abandoned stack.
#[cfg(feature = "qtest-stack-overflow")]
unsafe fn run_on_stack(stack_top: u64, entry: extern "C" fn() -> !) -> ! {
    // SAFETY: the caller guarantees the stack contract above.
    unsafe { centaur_run_on_stack(stack_top, entry) }
}

/// Allocate one IST stack from a page table that is still being built.
fn allocate_ist(table: &mut PageTable<KernelFrames>, cpu: usize) -> Option<()> {
    for entry in IST_TOPS[cpu].iter().skip(1) {
        let stack = allocate(table, IST_STACK_SIZE)?;
        entry.store(stack.top, Ordering::Release);
    }
    Some(())
}

fn allocate(table: &mut PageTable<KernelFrames>, size: u64) -> Option<Stack> {
    let size = align_up(size)?;
    let guard = NEXT.fetch_add(size.checked_add(PAGE_SIZE)?, Ordering::AcqRel);
    let base = guard.checked_add(PAGE_SIZE)?;
    let top = base.checked_add(size)?;
    for page in 0..size / PAGE_SIZE {
        let physical = frame::alloc_frame()?;
        table
            .map(
                VirtAddr::try_new(base + page * PAGE_SIZE)?,
                physical,
                Permissions::kernel_data(),
            )
            .ok()?;
    }
    record_guard(guard, guard + PAGE_SIZE);
    Some(Stack { base, top, guard })
}

#[allow(dead_code)] // used by `free`, which is deferred for the same reason
fn remove_guard(start: u64) {
    let mut table = GUARDS.lock();
    let Some(index) = table.entries[..table.count]
        .iter()
        .position(|guard| guard.start == start)
    else {
        return;
    };
    for shift in index..table.count - 1 {
        table.entries[shift] = table.entries[shift + 1];
    }
    table.count -= 1;
}

fn record_guard(start: u64, end: u64) {
    let mut table = GUARDS.lock();
    if table.count < MAX_GUARDS {
        let index = table.count;
        table.entries[index] = Guard { start, end };
        table.count += 1;
    }
}

fn align_up(value: u64) -> Option<u64> {
    value
        .checked_add(PAGE_SIZE - 1)
        .map(|v| v & !(PAGE_SIZE - 1))
}
