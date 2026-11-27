//! CentaurOS PID 1: read files from the root filesystem and exercise
//! persistence/snapshots on a CentaurFS root.
//!
//! There is no global root path. The kernel gives PID 1 a root directory
//! capability as its first handle; this program opens everything relative to
//! that capability.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_abi::{
    ChannelHandle, FileStat, RingSetup, BOOTSTRAP_ROOT_HANDLE, CHANNEL_NONBLOCK, OPEN_CREATE,
    OPEN_READ, OPEN_WRITE, RIGHT_READ, RIGHT_WRITE, VMO_PROT_READ, VMO_PROT_WRITE,
};
use centaurlib::{exit, print_args, println, sys};

/// The userland entry point, called by `centaurlib`'s `_start`.
#[no_mangle]
extern "C" fn user_main() {
    let root = BOOTSTRAP_ROOT_HANDLE;
    print_file(root, b"etc/hello.txt");
    persist_once(root);
    ipc_once();
    ring_once();
    wait_many_once();
    bench_once();
}

/// Open, read, and print a whole file. A missing file is not fatal.
fn print_file(root: u64, path: &[u8]) {
    let fd = sys::open_at(root, path, OPEN_READ, RIGHT_READ);
    if fd < 0 {
        println!("init: openat failed: {fd}");
        exit(2);
    }
    let mut buffer = [0u8; 256];
    let count = sys::read(fd as u64, &mut buffer);
    if count < 0 {
        println!("init: read failed: {count}");
        exit(3);
    }
    let count = count as usize;
    if count == 0 {
        println!("init: file is empty");
        exit(4);
    }
    let bytes = &buffer[..count];
    if let Ok(text) = core::str::from_utf8(bytes) {
        print_args(format_args!("{text}"));
        if !text.ends_with('\n') {
            println!();
        }
    } else {
        let _ = sys::debug_write(bytes);
        println!();
    }
    println!("QTEST: initramfs read ok bytes={count}");
}

/// Exercise Persistence and snapshots when the root provides `etc/persist.txt`.
///
/// The disk image ships the file with `original`. The first boot records a
/// snapshot, then writes `modified`. A later boot sees `modified`; a boot with
/// `snapshot=base` sees `original` again before this function rewrites it.
fn persist_once(root: u64) {
    let fd = sys::open_at(root, b"etc/persist.txt", OPEN_READ, RIGHT_READ);
    if fd < 0 {
        return;
    }
    let fd = fd as u64;
    let mut stat = FileStat::default();
    if sys::stat(fd, &mut stat) < 0 {
        return;
    }
    let mut data = [0u8; 64];
    let count = sys::read(fd, &mut data);
    if count < 0 {
        return;
    }
    let count = count as usize;
    print_args(format_args!("QTEST: persist data="));
    let _ = sys::debug_write(&data[..count]);
    if count == 0 || data[count - 1] != b'\n' {
        println!();
    }

    let original = &data[..count] == b"original\n" || &data[..count] == b"original";
    if !original {
        // Second boot: the first boot left `modified`, so test that rollback
        // restores the snapshot content.
        if &data[..count] == b"modified\n" {
            let rollback = sys::snapshot_rollback(root, b"base");
            if rollback >= 0 {
                let fd = sys::open_at(root, b"etc/persist.txt", OPEN_READ, RIGHT_READ);
                if fd >= 0 {
                    let mut restored = [0u8; 64];
                    let restored_count = sys::read(fd as u64, &mut restored);
                    if restored_count > 0 {
                        print_args(format_args!("QTEST: rollback data="));
                        let _ = sys::debug_write(&restored[..restored_count as usize]);
                    }
                }
            }
        }
        return;
    }

    let snapshot = sys::snapshot_create(root, b"base");
    if snapshot >= 0 {
        println!("QTEST: snapshot base created id={snapshot}");
    }

    let write_fd = sys::open_at(
        root,
        b"etc/persist.txt",
        OPEN_CREATE | OPEN_WRITE,
        RIGHT_WRITE,
    );
    if write_fd < 0 {
        println!("init: cannot open persist file for write: {write_fd}");
        return;
    }
    let written = sys::write(write_fd as u64, b"modified\n");
    if written < 0 {
        println!("init: persist write failed: {written}");
    } else {
        println!("QTEST: persist wrote modified");
    }
}

/// Exercise the Phase 8 IPC and VMO system calls from ring 3.
///
/// Every failure is reported (rather than panicking) so a broken syscall shows
/// up as a missing `QTEST: ipc ok` marker in the boot log.
fn ipc_once() {
    let mut ok = true;
    let mut endpoints = [0u64; 2];
    if sys::channel_create(&mut endpoints) < 0 {
        println!("QTEST: ipc FAILED channel_create");
        return;
    }
    let (client, server) = (endpoints[0], endpoints[1]);
    let mut buffer = [0u8; 64];
    let mut caps = [0u64; 8];

    // Ping-pong over the two ends.
    ok &= sys::channel_send(client, b"ping", &[], 0) == 0;
    let length = sys::channel_recv(server, &mut buffer, &mut caps, 0);
    ok &= length == 4 && &buffer[..4] == b"ping";
    ok &= sys::channel_send(server, b"pong", &[], 0) == 0;
    let length = sys::channel_recv(client, &mut buffer, &mut caps, 0);
    ok &= length == 4 && &buffer[..4] == b"pong";

    // VMO: create, map, write through the mapping, read back, then unmap.
    let vmo = sys::vmo_create(8192, 0);
    ok &= vmo >= 0;
    if vmo >= 0 {
        let vmo = vmo as u64;
        let address = 0x2000_0000u64;
        ok &= sys::vmo_map(vmo, address, 0, 8192, VMO_PROT_READ | VMO_PROT_WRITE) == 0;
        let mapped = address as *mut u8;
        // SAFETY: `vmo_map` mapped two writable pages at a fixed user address
        // that does not overlap this program's image or stack.
        unsafe {
            for index in 0..4 {
                *mapped.add(index) = b'W';
            }
        }
        let mut check = [0u8; 4];
        ok &= sys::vmo_read(vmo, 0, &mut check) == 4 && check == *b"WWWW";
        ok &= sys::vmo_write(vmo, 4, b"xyz") == 3;
        let mut through_mapping = [0u8; 3];
        // SAFETY: bytes 4..7 were written to the same mapped range above.
        unsafe {
            for index in 0..3 {
                through_mapping[index] = *mapped.add(4 + index);
            }
        }
        ok &= through_mapping == *b"xyz";
        ok &= sys::vmo_unmap(vmo, address, 8192) == 0;

        // Move the VMO handle through the channel, attenuated to READ.
        let transfer = ChannelHandle {
            handle: vmo,
            rights: RIGHT_READ,
        };
        ok &= sys::channel_send(client, b"cap", &[transfer], 0) == 0;
        let mut received = [0u64; 1];
        let length = sys::channel_recv(server, &mut buffer, &mut received, 0);
        ok &= length == 3 && &buffer[..3] == b"cap";
        // The sender no longer holds the handle: it moved, not copied.
        ok &= sys::cap_info(vmo) < 0;
        let info = sys::cap_info(received[0]);
        ok &= info >= 0 && (info >> 32) == RIGHT_READ as i64;
        ok &= sys::cap_drop(received[0]) == 0;
    }

    // Closing one end makes a non-blocking receive report end-of-stream.
    ok &= sys::cap_drop(server) == 0;
    ok &= sys::channel_recv(client, &mut buffer, &mut caps, CHANNEL_NONBLOCK) == 0;
    ok &= sys::cap_drop(client) == 0;

    // Signal set/clear/wait and a finite timeout.
    let signal = sys::signal_create();
    ok &= signal >= 0;
    if signal >= 0 {
        let signal = signal as u64;
        ok &= sys::signal_set(signal) == 0;
        ok &= sys::signal_wait(signal, 0) == 0;
        ok &= sys::signal_clear(signal) == 0;
        ok &= sys::signal_wait(signal, 1_000_000) == -110; // ETIMEDOUT
        ok &= sys::cap_drop(signal) == 0;
    }

    // Futex: a mismatched value does not block, and an empty wake is a no-op.
    let word: u32 = 7;
    ok &= sys::wait_on(&word, 8, 0) == -11; // EAGAIN
    ok &= sys::wake(&word, 1) == 0;

    if ok {
        println!("QTEST: ipc ok");
    } else {
        println!("QTEST: ipc FAILED");
    }
}

// ---------------------------------------------------------------------------
// Phase 8.2: submission/completion ring
// ---------------------------------------------------------------------------

/// Number of NOP SQEs the producer submits.
const RING_COUNT: u32 = 256;
/// SQ entries used by the test.
const RING_SQ_ENTRIES: u32 = 64;
/// CQ entries used by the test.
const RING_CQ_ENTRIES: u32 = 128;

/// Ring handle shared with the producer thread.
static RING_HANDLE: AtomicU64 = AtomicU64::new(0);
/// User mapping base.
static RING_BASE: AtomicU64 = AtomicU64::new(0);
/// SQ byte offset.
static RING_SQ_OFFSET: AtomicU64 = AtomicU64::new(0);
/// Producer completion flag.
static RING_PRODUCER_DONE: AtomicBool = AtomicBool::new(false);

/// Return an atomic view of a ring header field.
fn ring_header_u32(base: u64, offset: u64) -> &'static core::sync::atomic::AtomicU32 {
    // SAFETY: `base` points at the mapped header page; every offset used here
    // is 4-byte aligned and inside the first 64 bytes.
    unsafe { &*((base + offset) as *const core::sync::atomic::AtomicU32) }
}

/// Encode a NOP SQE.
fn nop_sqe(user_data: u64) -> [u8; 64] {
    let mut bytes = [0u8; 64];
    bytes[8..16].copy_from_slice(&user_data.to_le_bytes());
    bytes
}

/// Copy one SQE into a submission slot.
fn write_sqe(base: u64, sq_offset: u64, index: u32, mask: u32, bytes: &[u8; 64]) {
    let slot = (index & mask) as u64;
    let address = base + sq_offset + slot * 64;
    // SAFETY: `address` is one 64-byte slot in the mapped submission queue.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, 64);
    }
}

/// Read one CQE as `(user_data, result)`.
fn read_cqe(base: u64, cq_offset: u64, index: u32, mask: u32) -> (u64, i32) {
    let slot = (index & mask) as u64;
    let address = base + cq_offset + slot * 16;
    let mut bytes = [0u8; 16];
    // SAFETY: `address` is one 16-byte slot in the mapped completion queue.
    unsafe {
        core::ptr::copy_nonoverlapping(address as *const u8, bytes.as_mut_ptr(), 16);
    }
    (
        u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes")),
        i32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes")),
    )
}

/// Producer thread: write NOP SQEs while respecting SQ backpressure.
extern "C" fn ring_producer() {
    let base = RING_BASE.load(Ordering::Acquire);
    let sq_offset = RING_SQ_OFFSET.load(Ordering::Acquire);
    let mask = RING_SQ_ENTRIES - 1;
    let tail = ring_header_u32(base, 4);
    let head = ring_header_u32(base, 0);
    let mut written = 0u32;
    while written < RING_COUNT {
        let current_tail = tail.load(Ordering::Relaxed);
        let current_head = head.load(Ordering::Acquire);
        if current_tail.wrapping_sub(current_head) >= RING_SQ_ENTRIES {
            sys::yield_now();
            continue;
        }
        write_sqe(
            base,
            sq_offset,
            current_tail,
            mask,
            &nop_sqe(written as u64),
        );
        tail.store(current_tail.wrapping_add(1), Ordering::Release);
        written += 1;
    }
    RING_PRODUCER_DONE.store(true, Ordering::Release);
    sys::exit(0)
}

/// Exercise the ring from ring 3 with a producer and a consumer on different
/// threads (MG 8.2 ordering stress), then check a malformed SQE.
fn ring_once() {
    let mut setup = RingSetup::default();
    let result = sys::ring_setup(RING_SQ_ENTRIES, RING_CQ_ENTRIES, &mut setup);
    if result < 0 {
        println!("QTEST: ring FAILED setup {result}");
        return;
    }
    RING_HANDLE.store(setup.handle, Ordering::Release);
    RING_BASE.store(setup.base, Ordering::Release);
    RING_SQ_OFFSET.store(setup.sq_offset as u64, Ordering::Release);
    RING_PRODUCER_DONE.store(false, Ordering::Release);

    if sys::thread_create(ring_producer) < 0 {
        println!("QTEST: ring FAILED thread_create");
        return;
    }

    let base = setup.base;
    let sq_offset = setup.sq_offset as u64;
    let cq_offset = setup.cq_offset as u64;
    let sq_mask = setup.sq_entries - 1;
    let cq_mask = setup.cq_entries - 1;
    let sq_tail = ring_header_u32(base, 4);
    let cq_tail = ring_header_u32(base, 12);
    let cq_head = ring_header_u32(base, 8);

    let mut ok = true;
    let mut submitted = 0u32;
    let mut completed = 0u32;
    while completed < RING_COUNT {
        let tail = sq_tail.load(Ordering::Acquire);
        let available = tail.wrapping_sub(submitted);
        if available > 0 {
            let count = available
                .min(RING_SQ_ENTRIES / 2)
                .min(RING_COUNT - completed);
            if count == 0 {
                break;
            }
            let result = sys::ring_enter(setup.handle, count as u64, 0, 0);
            if result != count as i64 {
                ok = false;
                break;
            }
            submitted += count;
        } else if RING_PRODUCER_DONE.load(Ordering::Acquire) {
            break;
        } else {
            sys::yield_now();
        }

        let tail = cq_tail.load(Ordering::Acquire);
        let mut head = cq_head.load(Ordering::Relaxed);
        while head != tail {
            let (user_data, result) = read_cqe(base, cq_offset, head, cq_mask);
            if user_data != completed as u64 || result != 0 {
                ok = false;
            }
            head = head.wrapping_add(1);
            completed += 1;
        }
        cq_head.store(head, Ordering::Release);
    }

    // A malformed opcode must produce a negative completion, not a panic.
    let sq_head = ring_header_u32(base, 0);
    let mut spins = 0u32;
    while sq_tail
        .load(Ordering::Acquire)
        .wrapping_sub(sq_head.load(Ordering::Acquire))
        >= RING_SQ_ENTRIES
        && spins < 100_000
    {
        sys::yield_now();
        spins += 1;
    }
    let mut bad = [0u8; 64];
    bad[0] = 0xFF;
    bad[8..16].copy_from_slice(&0xDEADu64.to_le_bytes());
    let tail = sq_tail.load(Ordering::Relaxed);
    write_sqe(base, sq_offset, tail, sq_mask, &bad);
    sq_tail.store(tail.wrapping_add(1), Ordering::Release);
    let malformed = sys::ring_enter(setup.handle, 1, 0, 0);
    let mut completion = (0u64, 0i32);
    if malformed == 1 {
        let tail = cq_tail.load(Ordering::Acquire);
        let mut head = cq_head.load(Ordering::Relaxed);
        while head != tail {
            let entry = read_cqe(base, cq_offset, head, cq_mask);
            if entry.0 == 0xDEAD {
                completion = entry;
            }
            head = head.wrapping_add(1);
        }
        cq_head.store(head, Ordering::Release);
    }
    ok &= malformed == 1 && completion.0 == 0xDEAD && completion.1 == -22;

    // Let the producer finish even if the consumer loop aborted early.
    if !RING_PRODUCER_DONE.load(Ordering::Acquire) {
        sys::yield_now();
    }
    ok &= sys::cap_drop(setup.handle) == 0;

    if ok {
        println!(
            "QTEST: ring ok produced={} completed={} malformed={} entries={}",
            RING_COUNT, completed, completion.1, RING_SQ_ENTRIES
        );
    } else {
        println!(
            "QTEST: ring FAILED submitted={} completed={} malformed={}",
            submitted, completed, malformed
        );
    }
}

// ---------------------------------------------------------------------------
// Phase 8.3: wait_many and the ring/syscall benchmark
// ---------------------------------------------------------------------------

/// Exercise `wait_many` over signals and a channel end.
fn wait_many_once() {
    let mut ok = true;
    let first = sys::signal_create();
    let second = sys::signal_create();
    ok &= first >= 0 && second >= 0;
    if first >= 0 && second >= 0 {
        let handles = [first as u64, second as u64];
        ok &= sys::wait_many(&handles, 0, 0) == -110; // both clear
        ok &= sys::signal_set(second as u64) == 0;
        ok &= sys::wait_many(&handles, 0, 0) == 1;
        // Only the still-clear first signal is selected.
        ok &= sys::wait_many(&handles, 0b01, 0) == -110;
        ok &= sys::cap_drop(first as u64) == 0;
        ok &= sys::cap_drop(second as u64) == 0;
    }

    let mut endpoints = [0u64; 2];
    if sys::channel_create(&mut endpoints) == 0 {
        ok &= sys::channel_send(endpoints[0], b"x", &[], 0) == 0;
        let server = [endpoints[1]];
        ok &= sys::wait_many(&server, 0, 0) == 0;
        let mut buffer = [0u8; 4];
        let mut caps = [0u64; 1];
        ok &= sys::channel_recv(endpoints[1], &mut buffer, &mut caps, 0) == 1;
        ok &= sys::cap_drop(endpoints[0]) == 0;
        ok &= sys::cap_drop(endpoints[1]) == 0;
    } else {
        ok = false;
    }

    if ok {
        println!("QTEST: wait_many ok");
    } else {
        println!("QTEST: wait_many FAILED");
    }
}

/// Read the time-stamp counter.
fn rdtsc() -> u64 {
    // SAFETY: `rdtsc` is a read-only timestamp instruction available on every
    // x86_64 CPU QEMU models for this target.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Time one million NOPs through the synchronous syscall path and through ring
/// batches of 1, 32, and 128.
fn bench_once() {
    const TOTAL: u64 = 1_000_000;

    let start = rdtsc();
    let mut sync_ok = true;
    for _ in 0..TOTAL {
        if sys::nop() != 0 {
            sync_ok = false;
            break;
        }
    }
    let sync = rdtsc().saturating_sub(start) / TOTAL;

    let ring1 = ring_bench(1);
    let ring32 = ring_bench(32);
    let ring128 = ring_bench(128);
    match (sync_ok, ring1, ring32, ring128) {
        (true, Some(ring1), Some(ring32), Some(ring128)) => {
            println!(
                "QTEST: bench sync={} ring1={} ring32={} ring128={} cycles_per_op",
                sync, ring1, ring32, ring128
            );
        }
        _ => println!("QTEST: bench FAILED"),
    }
}

/// Submit `TOTAL` NOP SQEs in batches of `batch`, returning cycles per op.
fn ring_bench(batch: u32) -> Option<u64> {
    const TOTAL: u64 = 1_000_000;
    let mut setup = RingSetup::default();
    if sys::ring_setup(128, 256, &mut setup) < 0 {
        return None;
    }
    let base = setup.base;
    let sq_offset = setup.sq_offset as u64;
    let sq_mask = setup.sq_entries - 1;
    let sq_tail = ring_header_u32(base, 4);
    let cq_tail = ring_header_u32(base, 12);
    let cq_head = ring_header_u32(base, 8);
    let sqe = nop_sqe(0);
    let mut tail = 0u32;
    let mut submitted = 0u64;

    let start = rdtsc();
    while submitted < TOTAL {
        let count = (batch as u64).min(TOTAL - submitted) as u32;
        for _ in 0..count {
            write_sqe(base, sq_offset, tail, sq_mask, &sqe);
            tail = tail.wrapping_add(1);
        }
        sq_tail.store(tail, Ordering::Release);
        if sys::ring_enter(setup.handle, count as u64, 0, 0) != count as i64 {
            let _ = sys::cap_drop(setup.handle);
            return None;
        }
        // Drain every completion; correctness of the entries is covered by the
        // ordering test above.
        let completed = cq_tail.load(Ordering::Acquire);
        cq_head.store(completed, Ordering::Release);
        submitted += count as u64;
    }
    let cycles = rdtsc().saturating_sub(start) / TOTAL;
    let _ = sys::cap_drop(setup.handle);
    Some(cycles)
}
