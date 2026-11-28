//! SMP stress and correctness tests used by `qtest --case stress` and `soak`.
//!
//! The tests are compiled only with `qtest-stress`/`qtest-soak`, run after the
//! ordinary kernel self-tests and before userland. Every worker is a pinned
//! kernel thread, so the test also exercises per-CPU queues, affinity, work
//! stealing, IPIs, reaping, and the per-CPU heap magazines.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_sched::Class;

use crate::channel::ChannelEnd;
use crate::sync::Mutex;
use crate::{cpu, percpu, sched, smp, thread, timer};

use alloc::sync::Arc;

/// Thread-storm target.
const STORM_THREADS: u64 = 10_000;
/// Mutex increments per contending thread.
const MUTEX_LOOPS: u64 = 2_000;
/// Allocator iterations per CPU worker.
const ALLOC_LOOPS: u64 = 2_000;
/// Messages each channel producer sends.
const CHANNEL_MESSAGES: u64 = 500;
/// Channel producers.
const CHANNEL_PRODUCERS: u64 = 4;

static STORM_DONE: AtomicU64 = AtomicU64::new(0);
static MUTEX_VALUE: AtomicU64 = AtomicU64::new(0);
static MUTEX_DONE: AtomicU64 = AtomicU64::new(0);
static MUTEX_IDS: [AtomicU64; 8] = [const { AtomicU64::new(u64::MAX) }; 8];
static ALLOC_DONE: AtomicU64 = AtomicU64::new(0);
static CHANNEL_SENT: AtomicU64 = AtomicU64::new(0);
static CHANNEL_ERROR: AtomicU64 = AtomicU64::new(0);
static CHANNEL_END: Mutex<Option<Arc<ChannelEnd>>> = Mutex::new(None);
static TLB_ACTIVE: AtomicBool = AtomicBool::new(false);
static TLB_FAULTED: AtomicBool = AtomicBool::new(false);
static TLB_STOP: AtomicBool = AtomicBool::new(false);
static TLB_ADDRESS: AtomicU64 = AtomicU64::new(0);
static TLB_EXPECTED: AtomicU64 = AtomicU64::new(0);
static PROBE_STARTED: AtomicBool = AtomicBool::new(false);

/// Online CPUs as a vector, or CPU 0 when the mask is empty.
fn online_cpus() -> Vec<u32> {
    let mask = smp::online_mask();
    let mut cpus = Vec::new();
    for cpu in 0..percpu::MAX_CPUS as u32 {
        if mask & (1 << cpu) != 0 {
            cpus.push(cpu);
        }
    }
    if cpus.is_empty() {
        cpus.push(percpu::BOOT_CPU);
    }
    cpus
}

/// Wait for `counter` to reach `target`, sleeping in 1 ms slices.
fn wait_for(counter: &AtomicU64, target: u64, timeout_ticks: u64) -> bool {
    let start = timer::ticks();
    loop {
        if counter.load(Ordering::Acquire) >= target {
            return true;
        }
        if timer::ticks().saturating_sub(start) > timeout_ticks {
            return false;
        }
        // Poll with an explicit yield rather than a timer sleep: the stress
        // harness must not depend on the very wakeup path it is testing.
        sched::yield_now();
    }
}

extern "C" fn storm_worker() -> ! {
    STORM_DONE.fetch_add(1, Ordering::Release);
    thread::exit_current()
}

/// Spawn and exit `STORM_THREADS` threads while reaping keeps memory bounded.
fn thread_storm(cpus: &[u32]) -> bool {
    STORM_DONE.store(0, Ordering::Release);
    let mut spawned = 0u64;
    let start = timer::ticks();
    while spawned < STORM_THREADS {
        let cpu = cpus[(spawned as usize) % cpus.len()];
        match sched::spawn_on("storm", storm_worker, Class::Normal, cpu) {
            Some(_) => spawned += 1,
            None => {
                // At most MAX_THREADS live threads; wait for reaping.
                if timer::ticks().saturating_sub(start) > 20_000 {
                    let stats = crate::mm::frame::stats();
                    crate::kprintln!(
                        "STRESS: thread storm stalled spawned={} done={} live={} free_frames={}",
                        spawned,
                        STORM_DONE.load(Ordering::Acquire),
                        sched::thread_count(),
                        stats.free_frames,
                    );
                    return false;
                }
                sched::yield_now();
            }
        }
    }
    let completed = wait_for(&STORM_DONE, STORM_THREADS, 180_000);
    let live = sched::thread_count();
    let stats = crate::mm::frame::stats();
    let (freed, freed_ok) = crate::mm::stack::free_stats();
    crate::kprintln!(
        "STRESS: thread storm spawned={} completed={} live={} free_frames={} stack_free={}/{}",
        spawned,
        STORM_DONE.load(Ordering::Acquire),
        live,
        stats.free_frames,
        freed_ok,
        freed,
    );
    completed && STORM_DONE.load(Ordering::Acquire) == STORM_THREADS && live < sched::MAX_THREADS
}

static CONTEST: Mutex<u64> = Mutex::new(0);

extern "C" fn mutex_worker() -> ! {
    for _ in 0..MUTEX_LOOPS {
        let mut guard = CONTEST.lock();
        *guard += 1;
        drop(guard);
        if sched::now_ticks() & 0x3F == 0 {
            sched::yield_now();
        }
    }
    MUTEX_DONE.fetch_add(1, Ordering::Release);
    thread::exit_current()
}

/// Contend one sleeping mutex from every CPU.
fn mutex_contention(cpus: &[u32]) -> bool {
    *CONTEST.lock() = 0;
    MUTEX_DONE.store(0, Ordering::Release);
    for (slot, &cpu) in cpus.iter().enumerate() {
        MUTEX_IDS[slot].store(u64::MAX, Ordering::Relaxed);
        if let Some(id) = sched::spawn_on("mutex", mutex_worker, Class::Normal, cpu) {
            MUTEX_IDS[slot].store(id, Ordering::Release);
        } else {
            return false;
        }
    }
    let target = cpus.len() as u64 * MUTEX_LOOPS;
    let completed = wait_for(&MUTEX_DONE, cpus.len() as u64, 10_000);
    let value = *CONTEST.lock();
    if !completed || value != target {
        crate::kprintln!(
            "STRESS: mutex stuck done={} value={} locked={} owner={:?} waiters={}",
            MUTEX_DONE.load(Ordering::Acquire),
            value,
            CONTEST.is_locked(),
            CONTEST.owner(),
            CONTEST.waiters(),
        );
        for slot in 0..cpus.len() {
            let id = MUTEX_IDS[slot].load(Ordering::Acquire);
            crate::kprintln!(
                "STRESS: mutex worker {} id {} state {:?}",
                slot,
                id,
                sched::state_of(id)
            );
        }
    }
    crate::kprintln!(
        "STRESS: mutex value={} expected={} workers={}",
        value,
        target,
        MUTEX_DONE.load(Ordering::Acquire)
    );
    completed && value == target
}

extern "C" fn alloc_worker() -> ! {
    for iteration in 0..ALLOC_LOOPS {
        let mut values: Vec<u64> = Vec::new();
        let count = 1 + (iteration as usize % 64);
        for value in 0..count {
            values.push(value as u64 ^ iteration);
        }
        if values.len() != count || values[count / 2] != (count / 2) as u64 ^ iteration {
            CHANNEL_ERROR.fetch_add(1, Ordering::Relaxed);
            break;
        }
        // Exercise a larger allocation and an over-aligned one.
        let large = alloc::vec![0xAAu8; 4096];
        if large.len() != 4096 || large[4095] != 0xAA {
            CHANNEL_ERROR.fetch_add(1, Ordering::Relaxed);
            break;
        }
    }
    ALLOC_DONE.fetch_add(1, Ordering::Release);
    thread::exit_current()
}

/// Allocate and free across every CPU (exercises per-CPU magazines).
fn allocator_stress(cpus: &[u32]) -> bool {
    CHANNEL_ERROR.store(0, Ordering::Relaxed);
    ALLOC_DONE.store(0, Ordering::Release);
    for &cpu in cpus {
        if sched::spawn_on("alloc", alloc_worker, Class::Normal, cpu).is_none() {
            return false;
        }
    }
    let passed = wait_for(&ALLOC_DONE, cpus.len() as u64, 120_000)
        && CHANNEL_ERROR.load(Ordering::Relaxed) == 0;
    crate::kprintln!(
        "STRESS: alloc workers={} errors={}",
        ALLOC_DONE.load(Ordering::Acquire),
        CHANNEL_ERROR.load(Ordering::Relaxed)
    );
    passed
}

extern "C" fn channel_producer() -> ! {
    let sender = CHANNEL_END.lock().as_ref().cloned();
    let Some(sender) = sender else {
        CHANNEL_ERROR.fetch_add(1, Ordering::Relaxed);
        thread::exit_current();
    };
    let tag = percpu::cpu_id() as u64;
    for sequence in 0..CHANNEL_MESSAGES {
        let payload = (tag << 32) | sequence;
        if sender
            .send_with_handles(&payload.to_le_bytes(), Vec::new(), true)
            .is_err()
        {
            CHANNEL_ERROR.fetch_add(1, Ordering::Relaxed);
            break;
        }
        CHANNEL_SENT.fetch_add(1, Ordering::Relaxed);
    }
    thread::exit_current()
}

/// Multiple producer threads feed one receiver (ring/channel stress).
fn channel_stress(cpus: &[u32]) -> bool {
    let (sender, receiver) = crate::channel::Channel::create();
    *CHANNEL_END.lock() = Some(sender);
    CHANNEL_SENT.store(0, Ordering::Relaxed);
    CHANNEL_ERROR.store(0, Ordering::Relaxed);

    for index in 0..CHANNEL_PRODUCERS as usize {
        let cpu = cpus[index % cpus.len()];
        if sched::spawn_on("producer", channel_producer, Class::Normal, cpu).is_none() {
            *CHANNEL_END.lock() = None;
            return false;
        }
    }

    let expected = CHANNEL_PRODUCERS * CHANNEL_MESSAGES;
    let mut received = 0u64;
    let start = timer::ticks();
    while received < expected {
        match receiver.recv(8, 0, false) {
            Ok(Some(message)) => {
                if message.data.len() != 8 {
                    CHANNEL_ERROR.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                received += 1;
            }
            Ok(None) | Err(_) => {
                if timer::ticks().saturating_sub(start) > 120_000 {
                    break;
                }
                sched::yield_now();
            }
        }
    }
    // Drop the producers' shared handle and drain.
    *CHANNEL_END.lock() = None;
    while let Ok(Some(_)) = receiver.recv(8, 0, false) {
        received += 1;
    }
    let errors = CHANNEL_ERROR.load(Ordering::Relaxed);
    crate::kprintln!(
        "STRESS: channel received={}/{} sent={} errors={}",
        received,
        expected,
        CHANNEL_SENT.load(Ordering::Relaxed),
        errors
    );
    received == expected && errors == 0
}

extern "C" fn tlb_probe() -> ! {
    PROBE_STARTED.store(true, Ordering::Release);
    let address = TLB_ADDRESS.load(Ordering::Acquire) as *const u64;
    let expected = TLB_EXPECTED.load(Ordering::Acquire);
    loop {
        // SAFETY: the test maps this address before releasing the probe and
        // unmaps it while the probe runs. A stale mapping would return the
        // expected value; a correct shootdown makes this load fault and the
        // page-fault path exits the thread.
        let value = unsafe { core::ptr::read_volatile(address) };
        if value != expected {
            CHANNEL_ERROR.fetch_add(1, Ordering::Relaxed);
        }
        if TLB_STOP.load(Ordering::Acquire) {
            break;
        }
    }
    thread::exit_current()
}

/// Whether a page fault at `address` belongs to the TLB probe.
pub fn tlb_probe_fault(address: u64) -> bool {
    TLB_ACTIVE.load(Ordering::Acquire) && address == TLB_ADDRESS.load(Ordering::Acquire)
}

/// Record that the probe took the expected fault.
pub fn tlb_probe_handled() {
    TLB_FAULTED.store(true, Ordering::Release);
}

/// Unmap a page while another CPU hammers it; it must fault, not read stale.
fn tlb_correctness(cpus: &[u32]) -> bool {
    let Some(target) = cpus.iter().copied().find(|&cpu| cpu != percpu::cpu_id()) else {
        crate::kprintln!("STRESS: tlb skipped (single CPU)");
        return true;
    };
    let Some(page) = crate::mm::stack::alloc(sched::THREAD_STACK_SIZE) else {
        return false;
    };
    let expected = 0x5A5A_1234_DEAD_BEEFu64;
    // SAFETY: the stack allocator returned an exclusive mapped page.
    unsafe { core::ptr::write_volatile(page.base as *mut u64, expected) };
    TLB_ADDRESS.store(page.base, Ordering::Release);
    TLB_EXPECTED.store(expected, Ordering::Release);
    TLB_FAULTED.store(false, Ordering::Release);
    TLB_STOP.store(false, Ordering::Release);
    TLB_ACTIVE.store(true, Ordering::Release);
    PROBE_STARTED.store(false, Ordering::Release);
    CHANNEL_ERROR.store(0, Ordering::Relaxed);

    if sched::spawn_on("tlb-probe", tlb_probe, Class::Realtime, target).is_none() {
        TLB_ACTIVE.store(false, Ordering::Release);
        return false;
    }
    let start = timer::ticks();
    while !PROBE_STARTED.load(Ordering::Acquire) {
        if timer::ticks().saturating_sub(start) > 2_000 {
            break;
        }
        sched::yield_now();
    }

    let Some(address) = centaur_mm::VirtAddr::try_new(page.base) else {
        TLB_ACTIVE.store(false, Ordering::Release);
        return false;
    };
    let unmapped = crate::mm::paging::unmap_pages(address, 1).is_ok();
    // Give the probe a chance to take the fault; then stop it.
    let start = timer::ticks();
    while !TLB_FAULTED.load(Ordering::Acquire) && timer::ticks().saturating_sub(start) < 2_000 {
        sched::yield_now();
    }
    TLB_STOP.store(true, Ordering::Release);
    sched::sleep_ns(1_000_000);
    let faulted = TLB_FAULTED.load(Ordering::Acquire);
    let corrupted = CHANNEL_ERROR.load(Ordering::Relaxed) != 0;
    TLB_ACTIVE.store(false, Ordering::Release);
    crate::kprintln!(
        "STRESS: tlb unmapped={} faulted={} stale_reads={}",
        unmapped,
        faulted,
        corrupted as u8
    );
    unmapped && faulted && !corrupted
}

/// Run one pass of the stress suite. Returns whether every test passed.
pub fn run() -> bool {
    let cpus = online_cpus();
    crate::kprintln!("STRESS: start cpus={}", cpus.len());
    let storm = thread_storm(&cpus);
    let mutex = mutex_contention(&cpus);
    let alloc = allocator_stress(&cpus);
    let channel = channel_stress(&cpus);
    let tlb = tlb_correctness(&cpus);
    let passed = storm && mutex && alloc && channel && tlb;
    if passed {
        crate::kprintln!(
            "QTEST: stress ok cpus={} storm={} mutex={} alloc={} channel={} tlb={}",
            cpus.len(),
            STORM_THREADS,
            MUTEX_LOOPS * cpus.len() as u64,
            ALLOC_LOOPS * cpus.len() as u64,
            CHANNEL_PRODUCERS * CHANNEL_MESSAGES,
            tlb,
        );
    } else {
        crate::kprintln!(
            "QTEST: stress FAILED storm={} mutex={} alloc={} channel={} tlb={}",
            storm,
            mutex,
            alloc,
            channel,
            tlb,
        );
    }
    passed
}

/// Five-minute soak: repeat the stress suite until the tick deadline.
pub fn soak(seconds: u64) -> bool {
    let end = timer::ticks().saturating_add(seconds.saturating_mul(u64::from(timer::tick_hz())));
    let mut rounds = 0u64;
    while timer::ticks() < end {
        if !run() {
            return false;
        }
        rounds += 1;
        cpu::hlt();
    }
    crate::kprintln!("QTEST: soak ok seconds={} rounds={}", seconds, rounds);
    true
}
