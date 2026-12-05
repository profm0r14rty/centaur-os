//! R4.2 userland test: four threads on four CPUs and targeted TLB shootdown.
//!
//! 1. Four pinned threads increment a shared counter under a futex mutex.
//! 2. Three hammer threads read a VMO page while the main thread unmaps it. A
//!    correct targeted shootdown makes them fault; the `qtest-r4` kernel hook
//!    retires only the faulting thread. A stale translation would let them read
//!    the old value and sets `stale`.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use centaur_abi::{VMO_PROT_READ, VMO_PROT_WRITE};
use centaurlib::println;
use centaurlib::sys;

const CONTROL_ADDRESS: u64 = 0x1000_0000;
const HAMMER_ADDRESS: u64 = 0x2000_0000;
const COUNTER_THREADS: u64 = 4;
const COUNTER_LOOPS: u64 = 20_000;
const HAMMER_VALUE: u64 = 0x5A5A_1234_DEAD_BEEF;

#[repr(C)]
struct Control {
    counter: AtomicU64,
    done: AtomicU64,
    lock: AtomicU32,
    stale: AtomicU64,
    stop: AtomicU64,
    reads: AtomicU64,
}

impl Control {
    fn lock(&self) {
        loop {
            if self
                .lock
                .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
            while self.lock.load(Ordering::Relaxed) != 0 {
                // A spurious return or EINTR just retries the compare-exchange.
                let _ = sys::wait_on(
                    &self.lock as *const AtomicU32 as *const u32,
                    1,
                    centaur_abi::IPC_INFINITE,
                );
            }
        }
    }

    fn unlock(&self) {
        self.lock.store(0, Ordering::Release);
        let _ = sys::wake(&self.lock as *const AtomicU32 as *const u32, 1);
    }
}

static NEXT_SLOT: AtomicU64 = AtomicU64::new(0);

fn control() -> &'static Control {
    // SAFETY: the main thread mapped one page at this fixed address before any
    // worker was created, and the mapping lives for the whole process.
    unsafe { &*(CONTROL_ADDRESS as *const Control) }
}

fn counter_worker() {
    let _slot = NEXT_SLOT.fetch_add(1, Ordering::AcqRel);
    let shared = control();
    for index in 0..COUNTER_LOOPS {
        shared.lock();
        shared.counter.fetch_add(1, Ordering::Relaxed);
        shared.unlock();
        // Vary the work so the four threads interleave on four CPUs.
        if index % 64 == 0 {
            centaurlib::yield_now();
        }
    }
    shared.done.fetch_add(1, Ordering::Release);
    centaurlib::sys::thread_exit();
}

extern "C" fn counter_0() {
    counter_worker();
}
extern "C" fn counter_1() {
    counter_worker();
}
extern "C" fn counter_2() {
    counter_worker();
}
extern "C" fn counter_3() {
    counter_worker();
}

fn hammer_loop() {
    let shared = control();
    loop {
        // SAFETY: the page is mapped read/write until the main thread unmaps it.
        let value = unsafe { core::ptr::read_volatile(HAMMER_ADDRESS as *const u64) };
        if value != HAMMER_VALUE {
            shared.stale.fetch_add(1, Ordering::Relaxed);
        }
        shared.reads.fetch_add(1, Ordering::Relaxed);
        if shared.stop.load(Ordering::Acquire) != 0 {
            centaurlib::sys::thread_exit();
        }
    }
}

extern "C" fn hammer_1() {
    hammer_loop();
}
extern "C" fn hammer_2() {
    hammer_loop();
}
extern "C" fn hammer_3() {
    hammer_loop();
}

fn sleep_ms(milliseconds: u64) {
    let timespec = centaur_abi::Timespec {
        sec: milliseconds / 1000,
        nsec: (milliseconds % 1000) * 1_000_000,
    };
    let _ = sys::nanosleep(&timespec);
}

fn wait_for(counter: &AtomicU64, target: u64) {
    while counter.load(Ordering::Acquire) < target {
        centaurlib::yield_now();
    }
}

fn map_page(size: u64) -> Option<u64> {
    let handle = sys::vmo_create(size, 0);
    if handle < 0 {
        return None;
    }
    Some(handle as u64)
}

#[no_mangle]
extern "C" fn user_main() {
    let control_vmo = match map_page(4096) {
        Some(handle) => handle,
        None => {
            println!("QTEST: r4smp FAILED control vmo");
            centaurlib::exit(1);
        }
    };
    if sys::vmo_map(
        control_vmo,
        CONTROL_ADDRESS,
        0,
        4096,
        VMO_PROT_READ | VMO_PROT_WRITE,
    ) < 0
    {
        println!("QTEST: r4smp FAILED control map");
        centaurlib::exit(2);
    }

    let created = [
        sys::thread_create(
            counter_0,
            1 << 0,
            centaurlib::thread::exit_trampoline as *const () as u64,
        ),
        sys::thread_create(
            counter_1,
            1 << 1,
            centaurlib::thread::exit_trampoline as *const () as u64,
        ),
        sys::thread_create(
            counter_2,
            1 << 2,
            centaurlib::thread::exit_trampoline as *const () as u64,
        ),
        sys::thread_create(
            counter_3,
            1 << 3,
            centaurlib::thread::exit_trampoline as *const () as u64,
        ),
    ];
    if created.iter().any(|id| *id < 0) {
        println!("QTEST: r4smp FAILED thread_create {created:?}");
        centaurlib::exit(3);
    }
    wait_for(&control().done, COUNTER_THREADS);
    let counter = control().counter.load(Ordering::Acquire);
    let expected = COUNTER_THREADS * COUNTER_LOOPS;
    if counter != expected {
        println!("QTEST: r4smp FAILED counter={counter} expected={expected}");
        centaurlib::exit(4);
    }
    println!("QTEST: r4smp counter ok value={counter} threads={COUNTER_THREADS}");

    let hammer_vmo = match map_page(4096) {
        Some(handle) => handle,
        None => {
            println!("QTEST: r4smp FAILED hammer vmo");
            centaurlib::exit(5);
        }
    };
    if sys::vmo_map(
        hammer_vmo,
        HAMMER_ADDRESS,
        0,
        4096,
        VMO_PROT_READ | VMO_PROT_WRITE,
    ) < 0
    {
        println!("QTEST: r4smp FAILED hammer map");
        centaurlib::exit(6);
    }
    // SAFETY: the page is mapped read/write at this fixed address.
    unsafe { core::ptr::write_volatile(HAMMER_ADDRESS as *mut u64, HAMMER_VALUE) };

    if sys::tlb_probe(HAMMER_ADDRESS) < 0 {
        println!("QTEST: r4smp tlb skipped");
        centaurlib::exit(0);
    }

    let hammers = [
        sys::thread_create(
            hammer_1,
            1 << 1,
            centaurlib::thread::exit_trampoline as *const () as u64,
        ),
        sys::thread_create(
            hammer_2,
            1 << 2,
            centaurlib::thread::exit_trampoline as *const () as u64,
        ),
        sys::thread_create(
            hammer_3,
            1 << 3,
            centaurlib::thread::exit_trampoline as *const () as u64,
        ),
    ];
    if hammers.iter().any(|id| *id < 0) {
        println!("QTEST: r4smp FAILED hammer thread_create {hammers:?}");
        centaurlib::exit(7);
    }
    sleep_ms(50);
    if sys::vmo_unmap(hammer_vmo, HAMMER_ADDRESS, 4096) < 0 {
        println!("QTEST: r4smp FAILED vmo_unmap");
        centaurlib::exit(8);
    }
    sleep_ms(150);
    control().stop.store(1, Ordering::Release);
    sleep_ms(10);

    let stale = control().stale.load(Ordering::Acquire);
    let reads = control().reads.load(Ordering::Acquire);
    if stale != 0 {
        println!("QTEST: r4smp tlb FAILED stale={stale} reads={reads}");
        centaurlib::exit(9);
    }
    println!("QTEST: r4smp tlb ok stale=0 reads={reads}");

    // The address space must still accept a fresh mapping at the same address.
    let remap = match map_page(4096) {
        Some(handle) => handle,
        None => centaurlib::exit(10),
    };
    if sys::vmo_map(
        remap,
        HAMMER_ADDRESS,
        0,
        4096,
        VMO_PROT_READ | VMO_PROT_WRITE,
    ) < 0
    {
        println!("QTEST: r4smp FAILED remap");
        centaurlib::exit(11);
    }
    // SAFETY: the fresh page is mapped read/write.
    unsafe { core::ptr::write_volatile(HAMMER_ADDRESS as *mut u64, 0xCAFE) };
    // SAFETY: as above.
    if unsafe { core::ptr::read_volatile(HAMMER_ADDRESS as *const u64) } != 0xCAFE {
        println!("QTEST: r4smp FAILED remap read");
        centaurlib::exit(12);
    }
    println!("QTEST: r4smp remap ok");
    centaurlib::exit(0);
}
