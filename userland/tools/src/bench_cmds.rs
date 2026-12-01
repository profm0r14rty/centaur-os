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

/// Encode one SQE with the fields the ring benchmarks need.
fn encode_sqe(
    opcode: u8,
    handle: u64,
    address: u64,
    length: u32,
    offset: u64,
    token: u64,
) -> [u8; 64] {
    let mut bytes = [0u8; 64];
    bytes[0] = opcode;
    bytes[4..6].copy_from_slice(&u16::MAX.to_le_bytes());
    bytes[8..16].copy_from_slice(&token.to_le_bytes());
    bytes[16..24].copy_from_slice(&handle.to_le_bytes());
    bytes[24..32].copy_from_slice(&address.to_le_bytes());
    bytes[32..36].copy_from_slice(&length.to_le_bytes());
    bytes[40..48].copy_from_slice(&offset.to_le_bytes());
    bytes
}

/// Submit `RING_OPS` NOP SQEs in batches of `batch`; nanoseconds per operation.
fn ring_batch_ns(hz: u64, batch: u32) -> Option<u64> {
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
        let count = u64::from(batch).min(RING_OPS - submitted) as u32;
        for _ in 0..count {
            write_sqe(base, sq_offset, tail, mask, &sqe);
            tail = tail.wrapping_add(1);
        }
        sq_tail.store(tail, Ordering::Release);
        if sys::ring_enter(setup.handle, u64::from(count), 0, 0) != i64::from(count) {
            let _ = sys::cap_drop(setup.handle);
            return None;
        }
        cq_head.store(cq_tail.load(Ordering::Acquire), Ordering::Release);
        submitted += u64::from(count);
    }
    let cycles = rdtsc().saturating_sub(start);
    let _ = sys::cap_drop(setup.handle);
    Some(ns_per(hz, cycles, RING_OPS))
}

/// 4 KiB page-cache reads: through `read` and through the ring, over `bin/init`.
fn pagecache_read_ns(hz: u64) -> Option<(u64, u64)> {
    const READS: u64 = 20_000;
    let root = centaurlib::fs::root_handle();
    let Ok(file) = File::open_at(root, b"bin/init", OPEN_READ, RIGHT_READ) else {
        return None;
    };
    let mut buffer = vec![0u8; 4096];
    let _ = file.seek(0);
    let _ = file.read(&mut buffer);

    let start = rdtsc();
    for _ in 0..READS {
        let _ = file.seek(0);
        let _ = file.read(&mut buffer);
    }
    let sync_cycles = rdtsc().saturating_sub(start);

    let mut setup = RingSetup::default();
    if sys::ring_setup(16, 32, &mut setup) < 0 {
        return Some((ns_per(hz, sync_cycles, READS), 0));
    }
    let base = setup.base;
    let sq_offset = u64::from(setup.sq_offset);
    let mask = setup.sq_entries - 1;
    let sq_tail = header_u32(base, 4);
    let cq_tail = header_u32(base, 12);
    let cq_head = header_u32(base, 8);
    let sqe = encode_sqe(
        1,
        file.handle(),
        buffer.as_mut_ptr() as u64,
        buffer.len() as u32,
        0,
        0,
    );
    let batch = 8u64;
    let mut tail = 0u32;
    let mut submitted = 0u64;
    let mut failed = false;
    let start = rdtsc();
    while submitted < READS {
        let count = batch.min(READS - submitted) as u32;
        for _ in 0..count {
            write_sqe(base, sq_offset, tail, mask, &sqe);
            tail = tail.wrapping_add(1);
        }
        sq_tail.store(tail, Ordering::Release);
        if sys::ring_enter(setup.handle, u64::from(count), 0, 0) != i64::from(count) {
            failed = true;
            break;
        }
        if sys::ring_wait(setup.handle, u64::from(count), centaur_abi::IPC_INFINITE) < 0 {
            failed = true;
            break;
        }
        cq_head.store(cq_tail.load(Ordering::Acquire), Ordering::Release);
        submitted += u64::from(count);
    }
    let ring_cycles = if failed {
        0
    } else {
        rdtsc().saturating_sub(start)
    };
    let _ = sys::cap_drop(setup.handle);
    Some((
        ns_per(hz, sync_cycles, READS),
        if failed {
            0
        } else {
            ns_per(hz, ring_cycles, READS)
        },
    ))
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
    for batch in [1u32, 32, 128] {
        if let Some(value) = ring_batch_ns(hz, batch) {
            println!("BENCH: ring_nop{batch}_ns={value}");
        }
    }
    if let Some((sync, ring)) = pagecache_read_ns(hz) {
        println!("BENCH: pagecache_read_sync_ns={sync}");
        if ring != 0 {
            println!("BENCH: pagecache_read_ring_ns={ring}");
        } else {
            println!("BENCH: pagecache_read_ring_failed=1");
        }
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
