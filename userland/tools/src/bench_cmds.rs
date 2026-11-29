//! `bench`: the userland half of `xtask bench`.
//!
//! Every measurement is printed as a single `BENCH: key=value` line so the
//! host harness can parse it without a structured protocol. The tool measures
//! cycles with `RDTSC` and converts using a TSC frequency derived from the
//! kernel uptime clock. It deliberately keeps the working set small: a
//! benchmark that spends minutes in the copy-on-write filesystem tells us more
//! about the harness than about the kernel.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use alloc::vec;

use centaur_abi::{
    RingSetup, OPEN_CREATE, OPEN_READ, OPEN_WRITE, RIGHT_READ, RIGHT_WRITE, VMO_PROT_READ,
    VMO_PROT_WRITE,
};
use centaurlib::fs::File;
use centaurlib::{println, sys, thread};

/// CFS benchmark file size (16 pages).
const FILE_BYTES: usize = 64 * 1024;
/// CFS random operations.
const RANDOM_OPS: usize = 32;
/// Yield-based context switches.
const SWITCHES: u64 = 20_000;
/// Ring NOPs.
const RING_OPS: u64 = 100_000;
/// Null syscalls.
const NULL_OPS: u64 = 200_000;

/// Read the timestamp counter.
fn rdtsc() -> u64 {
    // SAFETY: RDTSC is available on every x86-64 CPU.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Derive the TSC frequency from the kernel's monotonic clock.
fn tsc_hz() -> u64 {
    let start = rdtsc();
    let start_ns = sys::uptime_ns().max(0) as u64;
    sys::sleep_ns(50_000_000);
    let end = rdtsc();
    let end_ns = sys::uptime_ns().max(0) as u64;
    let elapsed_ns = end_ns.saturating_sub(start_ns);
    if elapsed_ns == 0 {
        // A conservative fallback; only used before the timer is calibrated.
        return 3_000_000_000;
    }
    end.saturating_sub(start).saturating_mul(1_000_000_000) / elapsed_ns
}

/// Cycles to nanoseconds for `per_op` operations.
fn ns_per(hz: u64, cycles: u64, operations: u64) -> u64 {
    let operations = operations.max(1);
    cycles
        .saturating_mul(1_000_000_000)
        .saturating_div(hz.max(1))
        .saturating_div(operations)
}

/// State shared with the context-switch worker.
static SWITCHES_DONE: AtomicU64 = AtomicU64::new(0);
static WORKER_DONE: AtomicBool = AtomicBool::new(false);

extern "C" fn switch_worker() {
    let mut count = 0u64;
    while count < SWITCHES {
        SWITCHES_DONE.fetch_add(1, Ordering::Relaxed);
        count += 1;
        thread::yield_now();
    }
    WORKER_DONE.store(true, Ordering::Release);
    sys::thread_exit();
}

/// Measure a yield round trip between two threads.
fn context_switch(hz: u64) -> Option<u64> {
    WORKER_DONE.store(false, Ordering::Release);
    SWITCHES_DONE.store(0, Ordering::Relaxed);
    let worker = thread::spawn(switch_worker).ok()?;
    let _ = worker;
    let start = rdtsc();
    let mut count = 0u64;
    while count < SWITCHES {
        SWITCHES_DONE.fetch_add(1, Ordering::Relaxed);
        count += 1;
        thread::yield_now();
    }
    while !WORKER_DONE.load(Ordering::Acquire) {
        thread::yield_now();
    }
    let cycles = rdtsc().saturating_sub(start);
    Some(ns_per(hz, cycles, SWITCHES * 2))
}

/// A raw shared u32 used by the ring benchmark.
fn header_u32(base: u64, offset: u64) -> &'static core::sync::atomic::AtomicU32 {
    // SAFETY: `base` points at the ring header page, and every offset used is
    // 4-byte aligned inside its first 64 bytes.
    unsafe { &*((base + offset) as *const core::sync::atomic::AtomicU32) }
}

fn nop_sqe(user_data: u64) -> [u8; 64] {
    let mut bytes = [0u8; 64];
    bytes[8..16].copy_from_slice(&user_data.to_le_bytes());
    bytes
}

fn write_sqe(base: u64, sq_offset: u64, index: u32, mask: u32, bytes: &[u8; 64]) {
    let address = base + sq_offset + u64::from(index & mask) * 64;
    // SAFETY: one 64-byte submission slot inside the mapped ring.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, 64) };
}

/// Measure a NOP submitted through a ring, in 32-entry batches.
fn ring_nop(hz: u64) -> Option<u64> {
    let mut setup = RingSetup::default();
    if sys::ring_setup(128, 256, &mut setup) < 0 {
        return None;
    }
    let base = setup.base;
    let sq_offset = u64::from(setup.sq_offset);
    let mask = setup.sq_entries - 1;
    let sq_tail = header_u32(base, 4);
    let cq_tail = header_u32(base, 12);
    let cq_head = header_u32(base, 8);
    let sqe = nop_sqe(0);
    let mut tail = 0u32;
    let mut submitted = 0u64;
    let start = rdtsc();
    while submitted < RING_OPS {
        let count = 32u64.min(RING_OPS - submitted);
        for _ in 0..count {
            write_sqe(base, sq_offset, tail, mask, &sqe);
            tail = tail.wrapping_add(1);
        }
        sq_tail.store(tail, Ordering::Release);
        if sys::ring_enter(setup.handle, count, 0, 0) != count as i64 {
            let _ = sys::cap_drop(setup.handle);
            return None;
        }
        cq_head.store(cq_tail.load(Ordering::Acquire), Ordering::Release);
        submitted += count;
    }
    let cycles = rdtsc().saturating_sub(start);
    let _ = sys::cap_drop(setup.handle);
    Some(ns_per(hz, cycles, RING_OPS))
}

/// Measure sequential and random CFS operations.
fn cfs(hz: u64) {
    let root = centaurlib::fs::root_handle();
    let Ok(file) = File::open_at(
        root,
        b"bench.dat",
        OPEN_CREATE | OPEN_READ | OPEN_WRITE,
        RIGHT_READ | RIGHT_WRITE,
    ) else {
        println!("BENCH: cfs_unavailable=1");
        return;
    };
    let mut buffer = vec![0u8; 4096];
    for (index, byte) in buffer.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(31).wrapping_add(7);
    }

    let start = rdtsc();
    let mut written = 0usize;
    while written < FILE_BYTES {
        let count = file.write(&buffer).unwrap_or(0);
        if count == 0 {
            break;
        }
        written += count;
    }
    let write_cycles = rdtsc().saturating_sub(start);
    let _ = file.seek(0);

    let start = rdtsc();
    let mut read = 0usize;
    while read < FILE_BYTES {
        let count = file.read(&mut buffer).unwrap_or(0);
        if count == 0 {
            break;
        }
        read += count;
    }
    let read_cycles = rdtsc().saturating_sub(start);
    println!(
        "BENCH: cfs_seq_write_mbps={}",
        (written as u128 * u128::from(hz) / u128::from(write_cycles.max(1)) / (1024 * 1024)) as u64
    );
    println!(
        "BENCH: cfs_seq_read_mbps={}",
        (read as u128 * u128::from(hz) / u128::from(read_cycles.max(1)) / (1024 * 1024)) as u64
    );

    // A small deterministic LCG selects 4 KiB offsets.
    let mut state = 0x1234_5678_9ABC_DEF0u64;
    let pages = (FILE_BYTES / 4096) as u64;
    let start = rdtsc();
    for _ in 0..RANDOM_OPS {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let offset = (state % pages) * 4096;
        let _ = file.seek(offset);
        let _ = file.read(&mut buffer);
    }
    let random_read = rdtsc().saturating_sub(start);
    let start = rdtsc();
    for _ in 0..RANDOM_OPS {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let offset = (state % pages) * 4096;
        let _ = file.seek(offset);
        let _ = file.write(&buffer);
    }
    let random_write = rdtsc().saturating_sub(start);
    let hz128 = u128::from(hz);
    println!(
        "BENCH: cfs_rand_read_iops={}",
        (RANDOM_OPS as u128 * hz128 / u128::from(random_read.max(1))) as u64
    );
    println!(
        "BENCH: cfs_rand_write_iops={}",
        (RANDOM_OPS as u128 * hz128 / u128::from(random_write.max(1))) as u64
    );
}

/// Entry point.
pub fn main() {
    let hz = tsc_hz();
    println!("BENCH: tsc_hz={hz}");

    let start = rdtsc();
    for _ in 0..NULL_OPS {
        let _ = sys::nop();
    }
    let null_cycles = rdtsc().saturating_sub(start);
    println!(
        "BENCH: null_syscall_ns={}",
        ns_per(hz, null_cycles, NULL_OPS)
    );

    if let Some(value) = context_switch(hz) {
        println!("BENCH: context_switch_ns={value}");
    }
    if let Some(value) = ring_nop(hz) {
        println!("BENCH: ring_nop_ns={value}");
    }
    cfs(hz);

    // Touch a VMO eagerly: this is the cost userland can observe without a new
    // mapping syscall. The true demand-zero fault latency is measured by the
    // privileged `qtest-bench` boot.
    let size = 64 * 4096u64;
    let vmo = sys::vmo_create(size, 0);
    if vmo >= 0 {
        let address = 0x2000_0000u64;
        if sys::vmo_map(vmo as u64, address, 0, size, VMO_PROT_READ | VMO_PROT_WRITE) == 0 {
            let start = rdtsc();
            for page in 0..64u64 {
                // SAFETY: the VMO is mapped read/write at this exact range and
                // the process owns it until unmapping.
                unsafe {
                    let pointer = (address + page * 4096) as *mut u8;
                    core::ptr::write_volatile(pointer, page as u8);
                }
            }
            let cycles = rdtsc().saturating_sub(start);
            println!("BENCH: vmo_touch_ns={}", ns_per(hz, cycles, 64));
            let _ = sys::vmo_unmap(vmo as u64, address, size);
        }
        let _ = sys::cap_drop(vmo as u64);
    }

    println!("BENCH: done");
}
