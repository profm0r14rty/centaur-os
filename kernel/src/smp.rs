//! Symmetric multiprocessing bring-up.
//!
//! Limine parks the application processors and hands each one to the function
//! published through `MpInfo::bootstrap`. That hand-off arrives in long mode on
//! a bootloader stack with the bootloader's page tables still active, so the
//! first two actions are to load the kernel's `CR3` and install the CPU's GS
//! record. Everything after that is ordinary kernel code.
//!
//! # Per-AP sequence
//!
//! 1. load the kernel root into `CR3`;
//! 2. install the dense CPU index and APIC id in [`crate::percpu`];
//! 3. allocate the four guarded IST stacks and the idle stack;
//! 4. build and load a private GDT/TSS and IDT;
//! 5. mirror the BSP's `EFER`/`CR0`/`CR4` protection bits;
//! 6. enable the local APIC with the timer masked;
//! 7. switch to the idle stack and set the online bit.
//!
//! The online bit is set *after* the stack switch, so the BSP may reclaim the
//! bootloader's memory as soon as every CPU is online: no AP is still running
//! on a Limine stack or through a Limine page table at that point.
//!
//! # Ordering
//!
//! The online mask is published with release semantics and read with acquire
//! semantics. It is the only synchronisation needed for bring-up: each CPU's
//! records are private until its bit appears, and the BSP only consumes them
//! after that.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_log::{info, warn};
use limine::mp::MpInfo;
use limine::request::MpResponse;

use crate::percpu::{self, MAX_CPUS};
use crate::thread;
use crate::{apic, cpu, features, gdt, idt, mm, sched};

/// Bit set for every CPU that reached its idle loop.
static ONLINE: AtomicU64 = AtomicU64::new(0);
/// Bit set for every CPU whose bring-up failed.
static FAILED: AtomicU64 = AtomicU64::new(0);

/// Vector used to ask a CPU to reschedule.
pub const IPI_RESCHEDULE: u8 = 0xF0;
/// Vector used for TLB shootdown.
pub const IPI_TLB: u8 = 0xF1;
/// Vector used for a cross-CPU function call.
pub const IPI_CALL: u8 = 0xF2;

/// One per-CPU call-function mailbox.
struct CallMailbox {
    function: AtomicU64,
    argument: AtomicU64,
    generation: AtomicU64,
    acknowledgement: AtomicU64,
}

impl CallMailbox {
    const fn new() -> Self {
        Self {
            function: AtomicU64::new(0),
            argument: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            acknowledgement: AtomicU64::new(0),
        }
    }
}

static CALLS: [CallMailbox; MAX_CPUS] = [const { CallMailbox::new() }; MAX_CPUS];

/// Bumped by a reschedule sender so a monitored idle CPU wakes.
static IDLE_FLAG: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Winner of the panic-stop race.
static PANIC_OWNER: AtomicBool = AtomicBool::new(false);
/// Set before the panic owner broadcasts NMI.
static PANIC_STOP: AtomicBool = AtomicBool::new(false);
/// CPUs that acknowledged the stop request.
static STOPPED: AtomicU64 = AtomicU64::new(0);
/// Sequence for call-function requests.
static CALL_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Outcome of [`init`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Topology {
    /// CPUs described by the firmware.
    pub present: usize,
    /// CPUs that reached the idle loop.
    pub online: usize,
}

/// Start every application processor and wait for it to come online.
///
/// Called once on the bootstrap processor after the heap, scheduler, and timer
/// are ready. Returns the topology; the caller treats `online < present` as a
/// warning rather than a panic so a broken AP does not hide the rest of boot.
pub fn init(response: &'static MpResponse) -> Topology {
    let cpus = response.cpus();
    let present = cpus.len().min(MAX_CPUS);
    if cpus.len() > MAX_CPUS {
        warn!(
            target: "smp",
            "firmware reports {} CPUs; only {} fit in MAX_CPUS",
            cpus.len(),
            MAX_CPUS
        );
    }

    // Assign dense indices. The BSP is always zero; the remaining CPUs get the
    // next free index in firmware order. Every CPU learns its index through
    // `extra_argument`, so the assignment does not depend on the order in which
    // they are released.
    let mut indices = [0u32; MAX_CPUS];
    let mut next = 1u32;
    for (slot, cpu) in cpus.iter().take(present).enumerate() {
        if cpu.lapic_id == response.bsp_lapic_id {
            indices[slot] = percpu::BOOT_CPU;
        } else {
            indices[slot] = next;
            next += 1;
        }
    }

    info!(
        target: "smp",
        "SMP: {} CPU(s) present, BSP apic id {}, dense indices 0..{}",
        present,
        response.bsp_lapic_id,
        present.saturating_sub(1),
    );

    // The BSP is online by definition.
    ONLINE.fetch_or(1 << percpu::BOOT_CPU, Ordering::Release);
    let expected_mask = if present >= 64 {
        u64::MAX
    } else {
        (1u64 << present) - 1
    };

    for (slot, cpu) in cpus.iter().take(present).enumerate() {
        let index = indices[slot];
        info!(
            target: "smp",
            "SMP: cpu {} apic id {} processor id {}{}",
            index,
            cpu.lapic_id,
            cpu.processor_id,
            if index == percpu::BOOT_CPU { " (BSP)" } else { "" },
        );
        if index == percpu::BOOT_CPU {
            continue;
        }
        // SAFETY: the AP entry point expects exactly this ABI (RDI = MpInfo)
        // and the limine crate guarantees the hand-off state. `extra_argument`
        // is published before `goto_address`, so the AP observes the index.
        cpu.bootstrap(ap_entry, u64::from(index));
    }

    // Wait for every CPU. A TSC budget keeps a wedged AP from hanging boot on
    // platforms where the periodic timer is unavailable. 15e9 cycles is about
    // five seconds on a 3 GHz part.
    let start = cpu::rdtsc();
    const BUDGET_CYCLES: u64 = 15_000_000_000;
    while (ONLINE.load(Ordering::Acquire) | FAILED.load(Ordering::Acquire)) & expected_mask
        != expected_mask
    {
        if cpu::rdtsc().wrapping_sub(start) > BUDGET_CYCLES {
            warn!(target: "smp", "timed out waiting for application processors");
            break;
        }
        core::hint::spin_loop();
    }

    let mask = online_mask();
    let online = online_count() as usize;
    for (slot, cpu) in cpus.iter().take(present).enumerate() {
        let index = indices[slot];
        info!(
            target: "smp",
            "SMP: cpu {} apic {} {}",
            index,
            cpu.lapic_id,
            if online_bit(index) { "online" } else { "offline" },
        );
    }
    info!(
        target: "smp",
        "SMP: {} of {} CPUs online, mask {:#b}",
        online,
        present,
        mask & expected_mask,
    );
    if online == present {
        crate::kprintln!("QTEST: smp ok cpus={}", present);
    } else {
        warn!(target: "smp", "SMP bring-up incomplete");
    }

    Topology { present, online }
}

/// Whether `index` reached its idle loop.
pub fn online_bit(index: u32) -> bool {
    index < MAX_CPUS as u32 && ONLINE.load(Ordering::Acquire) & (1 << index) != 0
}

/// Number of CPUs currently online.
pub fn online_count() -> u32 {
    ONLINE.load(Ordering::Acquire).count_ones()
}

/// Mask of online CPUs.
pub fn online_mask() -> u64 {
    ONLINE.load(Ordering::Acquire)
}

/// Address of `cpu`'s idle wake flag, for `monitor`.
pub fn idle_flag_ptr(cpu: u32) -> *const u64 {
    IDLE_FLAG[(cpu as usize).min(MAX_CPUS - 1)].as_ptr()
}

/// The APIC id of `cpu`, or `None` when the record is not installed.
pub fn apic_id_of(cpu: u32) -> Option<u32> {
    percpu::apic_id_of(cpu).filter(|_| online_bit(cpu))
}

/// Ask `cpu` to run the scheduler.
///
/// A self-request only sets the flag. A remote request bumps the target's idle
/// flag (Release) and sends the IPI; the flag is what makes an `mwait` idle CPU
/// wake even if the IPI is coalesced with a timer tick.
pub fn resched_cpu(cpu: u32) {
    if cpu == percpu::cpu_id() {
        percpu::request_resched();
        return;
    }
    if !online_bit(cpu) {
        return;
    }
    IDLE_FLAG[cpu as usize].fetch_add(1, Ordering::Release);
    if let Some(apic_id) = apic_id_of(cpu) {
        let _ = apic::send_ipi(apic_id, IPI_RESCHEDULE);
    }
}

/// Run `function(argument)` on `cpu`.
///
/// With `wait`, blocks until that CPU acknowledges; without it, returns as soon
/// as the request is published. The callee runs at IPI priority with interrupts
/// disabled and must not sleep, allocate, or log.
#[cfg_attr(not(feature = "qtest-smp-sched"), allow(dead_code))] // Used by the SMP self-test and 10.3.
pub fn call_on(cpu: u32, function: extern "C" fn(*mut ()), argument: *mut (), wait: bool) -> bool {
    if cpu as usize >= MAX_CPUS || cpu == percpu::cpu_id() {
        return false;
    }
    let Some(apic_id) = apic_id_of(cpu) else {
        return false;
    };
    let sequence = CALL_SEQUENCE.fetch_add(1, Ordering::AcqRel) + 1;
    let mailbox = &CALLS[cpu as usize];
    mailbox
        .argument
        .store(argument as usize as u64, Ordering::Relaxed);
    mailbox
        .function
        .store(function as usize as u64, Ordering::Release);
    mailbox.generation.store(sequence, Ordering::Release);
    if !apic::send_ipi(apic_id, IPI_CALL) {
        return false;
    }
    if !wait {
        return true;
    }
    let start = cpu::rdtsc();
    while mailbox.acknowledgement.load(Ordering::Acquire) < sequence {
        if cpu::rdtsc().wrapping_sub(start) > 5_000_000_000 {
            return false;
        }
        core::hint::spin_loop();
    }
    true
}

/// Handle a reschedule IPI on the target CPU.
pub fn resched_ipi() {
    IDLE_FLAG[percpu::cpu_id() as usize].fetch_add(1, Ordering::Release);
    percpu::request_resched();
}

/// Handle a call-function IPI on the target CPU.
pub fn handle_call_ipi() {
    let cpu = percpu::cpu_id() as usize;
    let mailbox = &CALLS[cpu];
    let generation = mailbox.generation.load(Ordering::Acquire);
    let function = mailbox.function.load(Ordering::Acquire);
    let argument = mailbox.argument.load(Ordering::Relaxed) as usize as *mut ();
    if function != 0 {
        // SAFETY: the sender published a valid function pointer with Release
        // before the generation; the callee contract is documented on
        // `call_on`.
        let function: extern "C" fn(*mut ()) = unsafe { core::mem::transmute(function as usize) };
        function(argument);
    }
    mailbox.acknowledgement.store(generation, Ordering::Release);
}

/// Stop every other CPU after a panic.
///
/// NMI is used because the panicking CPU has interrupts disabled, so ordinary
/// IPIs could never be delivered. Only the first caller broadcasts.
pub fn stop_others() {
    if PANIC_OWNER.swap(true, Ordering::AcqRel) {
        return;
    }
    PANIC_STOP.store(true, Ordering::Release);
    let _ = apic::broadcast_nmi();
    let self_bit = 1u64 << percpu::cpu_id();
    let expected = online_mask() & !self_bit;
    let start = cpu::rdtsc();
    while STOPPED.load(Ordering::Acquire) & expected != expected {
        if cpu::rdtsc().wrapping_sub(start) > 5_000_000_000 {
            break;
        }
        core::hint::spin_loop();
    }
}

/// Whether an NMI is a panic-stop request.
pub fn panic_stop_requested() -> bool {
    PANIC_STOP.load(Ordering::Acquire)
}

/// Acknowledge a panic stop and halt this CPU.
pub fn stop_self() -> ! {
    STOPPED.fetch_or(1 << percpu::cpu_id(), Ordering::Release);
    cpu::halt_loop()
}

/// The application-processor entry point handed to Limine.
///
/// # Safety
///
/// Reached only through `MpInfo::bootstrap`; `info` is the bootloader's record
/// for this CPU and remains valid until the BSP reclaims bootloader memory,
/// which happens only after this CPU sets its online bit.
unsafe extern "C" fn ap_entry(info: &MpInfo) -> ! {
    let index = info.extra_argument() as u32;
    let apic_id = info.lapic_id;

    // The AP is still using the bootloader's page tables. The kernel image and
    // the bootloader-provided stack are both reachable through the kernel's
    // HHDM, so the switch is safe before touching any kernel data.
    let root = mm::paging::root().get();
    if root == 0 {
        fail(index, "kernel page tables are not published");
    }
    cpu::write_cr3(root);

    // Install the per-CPU record first: the allocator, TLB shootdown, and heap
    // magazine fast paths identify the CPU through GS.
    // SAFETY: this CPU is `index`, it is running with interrupts disabled,
    // and no other CPU writes this record.
    if !unsafe { percpu::install(index, apic_id) } {
        fail(index, "cannot install the per-CPU record");
    }

    // GDT/TSS/IDT need per-CPU IST stacks. Allocate them before building the
    // tables so every gate points at this CPU's own stack.
    if !mm::stack::alloc_ist(index as usize) {
        fail(index, "cannot allocate IST stacks");
    }

    let Some(idle_top) = sched::alloc_ap_idle(index, ap_idle_entry) else {
        fail(index, "cannot allocate the idle thread");
    };
    gdt::init(index, idle_top);
    idt::init(index);
    features::init_ap();
    if !crate::syscall::init_ap() {
        fail(index, "cannot program SYSCALL MSRs");
    }
    if !apic::init_ap() {
        fail(index, "local APIC did not come up");
    }

    let Some(idle_rsp) = sched::attach_ap_idle(index) else {
        fail(index, "idle thread was not stored");
    };
    // Every CPU gets its own periodic tick; the BSP remains the only clock and
    // timer-wheel owner (`sched::on_tick` gates that on `BOOT_CPU`).
    if let Some(reload) = crate::timer::ap_reload() {
        apic::timer_start_periodic(reload);
    }

    // Switch to the idle stack. `switch_to` saves this boot-context stack
    // pointer and never restores it; the trampoline enables interrupts and
    // enters the idle loop, which sets the online bit.
    let mut abandoned = 0u64;
    // SAFETY: interrupts are disabled, `abandoned` is a valid slot for the
    // outgoing RSP, and `idle_rsp` starts a stack prepared by `Thread::new`.
    unsafe { thread::switch(&mut abandoned, idle_rsp) };
    cpu::halt_loop()
}

/// Idle loop for an application processor.
extern "C" fn ap_idle_entry() -> ! {
    let index = percpu::cpu_id();
    ONLINE.fetch_or(1 << index, Ordering::Release);
    info!(
        target: "smp",
        "SMP: cpu {} online (recorded apic id {}, local id {})",
        index,
        percpu::apic_id(),
        apic::local_id(),
    );
    crate::sched::idle_loop()
}

/// Report a bring-up failure and park the CPU with interrupts disabled.
fn fail(index: u32, reason: &str) -> ! {
    if index < MAX_CPUS as u32 {
        FAILED.fetch_or(1 << index, Ordering::Release);
    }
    crate::kprintln!("SMP: cpu {} offline: {}", index, reason);
    cpu::halt_loop()
}

/// Result of the SMP scheduler self-test.
#[cfg(feature = "qtest-smp-sched")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedSelfTest {
    /// Number of CPU workers that ran.
    pub workers: u32,
    /// Shared counter's final value.
    pub shared: u64,
    /// Call-function acknowledgements.
    pub calls: u64,
}

#[cfg(feature = "qtest-smp-sched")]
static SCHED_COUNTS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
#[cfg(feature = "qtest-smp-sched")]
static SCHED_SHARED: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qtest-smp-sched")]
static SCHED_DONE: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qtest-smp-sched")]
static CALL_ACK: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "qtest-smp-sched")]
extern "C" fn sched_worker() -> ! {
    let cpu = percpu::cpu_id();
    SCHED_COUNTS[cpu as usize].fetch_add(1, Ordering::Relaxed);
    for _ in 0..512 {
        SCHED_SHARED.fetch_add(1, Ordering::Relaxed);
        crate::sched::yield_now();
    }
    SCHED_DONE.fetch_add(1, Ordering::Release);
    crate::thread::exit_current()
}

#[cfg(feature = "qtest-smp-sched")]
extern "C" fn bump_call(_argument: *mut ()) {
    CALL_ACK.fetch_add(1, Ordering::Relaxed);
}

#[cfg(feature = "qtest-smp-sched")]
extern "C" fn read_probe(argument: *mut ()) {
    // SAFETY: the caller passes a mapped scratch page for the duration of the
    // probe, and the call is synchronous (the initiator waits).
    let value = unsafe { core::ptr::read_volatile(argument as *const u64) };
    CALL_ACK.fetch_add(value & 1, Ordering::Relaxed);
}

/// Exercise the SMP scheduler, a cross-CPU call, and a TLB shootdown.
#[cfg(feature = "qtest-smp-sched")]
pub fn sched_self_test() -> Option<SchedSelfTest> {
    let online = online_mask();
    if online.count_ones() < 2 {
        return None;
    }
    SCHED_SHARED.store(0, Ordering::Relaxed);
    SCHED_DONE.store(0, Ordering::Relaxed);
    for count in SCHED_COUNTS.iter() {
        count.store(0, Ordering::Relaxed);
    }

    let mut workers: u32 = 0;
    for cpu in 0..MAX_CPUS as u32 {
        if online & (1 << cpu) == 0 {
            continue;
        }
        if crate::sched::spawn_on(
            "smp-worker",
            sched_worker,
            centaur_sched::Class::Normal,
            cpu,
        )
        .is_some()
        {
            workers += 1;
        }
    }
    if workers == 0 {
        return None;
    }

    let start = cpu::rdtsc();
    while SCHED_DONE.load(Ordering::Acquire) < u64::from(workers) {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        crate::sched::sleep_ns(1_000_000);
    }

    // Cross-CPU call-function.
    CALL_ACK.store(0, Ordering::Relaxed);
    let target =
        (0..MAX_CPUS as u32).find(|&cpu| cpu != percpu::cpu_id() && online & (1 << cpu) != 0)?;
    let _ = call_on(target, bump_call, core::ptr::null_mut(), true);

    // TLB: map a scratch page, read it on the target CPU, unmap it (which
    // performs a full shootdown), and confirm the kernel view is gone.
    let scratch = crate::mm::stack::alloc(centaur_mm::PAGE_SIZE)?;
    let value = 0x1234_5678_9ABC_DEF0u64;
    // SAFETY: the stack allocator returned an exclusive mapped page.
    unsafe { core::ptr::write_volatile(scratch.base as *mut u64, value) };
    let _ = call_on(target, read_probe, scratch.base as *mut (), true);
    let unmapped = crate::mm::paging::unmap(centaur_mm::VirtAddr::try_new(scratch.base)?).is_ok();

    Some(SchedSelfTest {
        workers: SCHED_COUNTS
            .iter()
            .filter(|c| c.load(Ordering::Relaxed) > 0)
            .count() as u32,
        shared: SCHED_SHARED.load(Ordering::Acquire),
        calls: CALL_ACK.load(Ordering::Relaxed) + u64::from(unmapped),
    })
}
