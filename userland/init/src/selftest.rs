//! Legacy PID 1 self-test driver, compiled only for test images.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_abi::CapTransfer;
use centaur_abi::{
    ChannelHandle, FileStat, RingSetup, BOOTSTRAP_ROOT_HANDLE, CHANNEL_NONBLOCK, OPEN_CREATE,
    OPEN_READ, OPEN_WRITE, RIGHT_READ, RIGHT_WRITE, VMO_PROT_READ, VMO_PROT_WRITE,
};
use centaur_manifest::{attenuate, parse_manifest, parse_policy, Decision};
use centaurlib::fs::File;
use centaurlib::{exit, print_args, println, proc, sys};

/// The network capability handle, or zero before acquisition.
static NET_HANDLE: AtomicU64 = AtomicU64::new(0);
/// The Hoofprint capability handle, or zero before acquisition.
static TRACE_HANDLE: AtomicU64 = AtomicU64::new(0);

/// The userland entry point, called by `centaurlib`'s `_start`.
pub fn run() {
    let root = BOOTSTRAP_ROOT_HANDLE;
    let net = sys::net_acquire();
    if net >= 0 {
        NET_HANDLE.store(net as u64, Ordering::Release);
        println!("QTEST: net capability handle={net}");
    }
    let trace = sys::trace_acquire();
    if trace >= 0 {
        TRACE_HANDLE.store(trace as u64, Ordering::Release);
        println!("QTEST: trace capability handle={trace}");
    }
    print_file(root, b"etc/hello.txt");
    persist_once(root);
    // The CentaurFS regression boots exist to exercise persistence and
    // rollback. Keep them single-threaded: the write-back path is not yet
    // stress-tested against userland threads, and the full userland suite runs
    // on the tmpfs boot instead.
    if exists(root, "etc/persist.txt") {
        println!("QTEST: cfs init done");
        // A normal disk root is the persistence/rollback regression only. The
        // `cfsfull` marker asks the same image to run the complete userland
        // suite on CentaurFS instead of tmpfs.
        if !exists(root, "etc/cfsfull") {
            run_bench(root, 0, true);
            crashlog_once(root);
            finish_boot(root);
        }
    }
    ipc_once();
    ring_once();
    wait_many_once();
    bench_once();
    heap_once();
    async_once(root);
    policy_once(root);
    crashlog_once(root);
    services_once(root);
    r4_once(root);
    r5_once(root);
    r6_once(root);
    threadret_once(root);
    finish_boot(root);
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
        u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]),
        i32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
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
    sys::thread_exit()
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

    if sys::thread_create(
        ring_producer,
        0,
        centaurlib::thread::exit_trampoline as *const () as u64,
    ) < 0
    {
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
    ok &= ring_sqpoll_once();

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

/// A ring whose submission queue the kernel polls.
///
/// Creating it consumes a `RingPoll` grant, so the call is capability-gated.
/// After writing one SQE the producer only rings the doorbell: `to_submit` must
/// be zero, because the poll thread is the only consumer of the queue.
fn ring_sqpoll_once() -> bool {
    let grant = sys::ring_poll_acquire();
    if grant < 0 {
        println!("QTEST: ring sqpoll skipped grant={grant}");
        return true;
    }
    let mut setup = RingSetup::default();
    let created =
        sys::ring_setup_sqpoll(RING_SQ_ENTRIES, RING_CQ_ENTRIES, grant as u64, &mut setup);
    if created < 0 {
        println!("QTEST: ring sqpoll FAILED setup={created}");
        let _ = sys::cap_drop(grant as u64);
        return false;
    }
    let base = setup.base;
    let sq_offset = setup.sq_offset as u64;
    let cq_offset = setup.cq_offset as u64;
    let sq_mask = RING_SQ_ENTRIES - 1;
    let cq_mask = RING_CQ_ENTRIES - 1;
    let sq_tail = ring_header_u32(base, 4);
    let sq_head = ring_header_u32(base, 0);
    let cq_tail = ring_header_u32(base, 12);
    let cq_head = ring_header_u32(base, 8);

    // Wait until the poll thread owns the queue.
    // Sleep rather than yield: the poll thread is a fresh kernel thread and has
    // to be scheduled at least once before it can own the queue.
    let mut spins = 0u32;
    while ring_header_u32(base, 32).load(Ordering::Acquire) & 1 == 0 && spins < 2_000 {
        sys::sleep_ns(1_000_000);
        spins += 1;
    }
    let flag = ring_header_u32(base, 32).load(Ordering::Acquire) & 1 == 1;
    // Submitting directly must be refused while the poll thread owns the queue.
    let refused = sys::ring_enter(setup.handle, 1, 0, 0) < 0;
    let mut ok = flag && refused;

    let marker = 0x5Au64;
    write_sqe(
        base,
        sq_offset,
        sq_tail.load(Ordering::Acquire),
        sq_mask,
        &nop_sqe(marker),
    );
    sq_tail.store(
        sq_tail.load(Ordering::Acquire).wrapping_add(1),
        Ordering::Release,
    );

    let mut spins = 0u32;
    let mut seen = (0u64, 0i32);
    while spins < 200_000 {
        // The doorbell; it is idempotent and also wakes a sleeping poll thread.
        let _ = sys::ring_enter(setup.handle, 0, 0, 1);
        let tail = cq_tail.load(Ordering::Acquire);
        let mut head = cq_head.load(Ordering::Relaxed);
        while head != tail {
            let entry = read_cqe(base, cq_offset, head, cq_mask);
            if entry.0 == marker {
                seen = entry;
            }
            head = head.wrapping_add(1);
        }
        if head != cq_head.load(Ordering::Relaxed) {
            cq_head.store(head, Ordering::Release);
        }
        if seen.0 == marker {
            break;
        }
        sys::sleep_ns(1_000_000);
        spins += 1;
    }
    let completed = seen.0 == marker && seen.1 == 0;
    let advanced = sq_head.load(Ordering::Acquire) >= 1;
    ok &= completed && advanced;
    let _ = sys::cap_drop(grant as u64);
    let _ = sys::cap_drop(setup.handle);
    if ok {
        println!("QTEST: ring sqpoll ok");
    } else {
        println!(
            "QTEST: ring sqpoll FAILED spins={spins} marker={} result={} flag={flag} refused={refused} completed={completed} advanced={advanced} head={}",
            seen.0,
            seen.1,
            sq_head.load(Ordering::Acquire)
        );
    }
    ok
}

// ---------------------------------------------------------------------------
// Phase 8.3: wait_many and the ring/syscall benchmark
// ---------------------------------------------------------------------------

/// Write end of the channel the late sender uses.
static WAIT_MANY_CHANNEL: AtomicU64 = AtomicU64::new(0);

/// Send one byte after a short delay, so the waiter blocks first.
extern "C" fn wait_many_sender() {
    sys::sleep_ns(50_000_000);
    let end = WAIT_MANY_CHANNEL.load(Ordering::Acquire);
    let _ = sys::channel_send(end, b"y", &[], 0);
    sys::thread_exit()
}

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

    // A blocking wait: register on an empty channel end, sleep, and wake when a
    // second thread sends. This is the event-driven path, not the poll.
    let mut endpoints = [0u64; 2];
    if sys::channel_create(&mut endpoints) == 0 {
        WAIT_MANY_CHANNEL.store(endpoints[0], Ordering::Release);
        if sys::thread_create(
            wait_many_sender,
            0,
            centaurlib::thread::exit_trampoline as *const () as u64,
        ) >= 0
        {
            let server = [endpoints[1]];
            ok &= sys::wait_many(&server, 0, 2_000_000_000) == 0;
            let mut buffer = [0u8; 4];
            let mut caps = [0u64; 1];
            ok &= sys::channel_recv(endpoints[1], &mut buffer, &mut caps, 0) == 1;
        } else {
            ok = false;
        }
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

/// Derive the TSC frequency from the kernel's monotonic clock.
fn tsc_hz_guest() -> u64 {
    let cycles = rdtsc();
    let nanos = centaurlib::rt::now_ns();
    sys::sleep_ns(10_000_000);
    let cycles = rdtsc().saturating_sub(cycles);
    let nanos = centaurlib::rt::now_ns().saturating_sub(nanos);
    if nanos == 0 {
        return 3_000_000_000;
    }
    cycles.saturating_mul(1_000_000_000) / nanos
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

/// Submit `TOTAL` NOP SQEs through a ring whose queue a kernel thread owns, in
/// batches of 32 with one doorbell each; returns nanoseconds per operation.
fn sqpoll_bench_ns() -> Option<u64> {
    const TOTAL: u64 = 1_000_000;
    let hz = tsc_hz_guest();
    let grant = sys::ring_poll_acquire();
    if grant < 0 {
        return None;
    }
    let mut setup = RingSetup::default();
    if sys::ring_setup_sqpoll(128, 256, grant as u64, &mut setup) < 0 {
        let _ = sys::cap_drop(grant as u64);
        return None;
    }
    let base = setup.base;
    let sq_offset = setup.sq_offset as u64;
    let sq_mask = setup.sq_entries - 1;
    let flags = ring_header_u32(base, 32);
    let sq_tail = ring_header_u32(base, 4);
    let sq_head = ring_header_u32(base, 0);
    let cq_tail = ring_header_u32(base, 12);
    let cq_head = ring_header_u32(base, 8);
    let mut spins = 0u32;
    while flags.load(Ordering::Acquire) & 1 == 0 && spins < 2_000 {
        sys::sleep_ns(1_000_000);
        spins += 1;
    }
    if flags.load(Ordering::Acquire) & 1 == 0 {
        let _ = sys::cap_drop(grant as u64);
        let _ = sys::cap_drop(setup.handle);
        return None;
    }
    let sqe = nop_sqe(0);
    let batch = 32u32;
    let mut tail = 0u32;
    let mut submitted = 0u64;
    let start = rdtsc();
    while submitted < TOTAL {
        let count = u64::from(batch).min(TOTAL - submitted) as u32;
        // Wait for room in the submission queue; the poll thread is the only
        // consumer. The wait is bounded so a poll thread that never runs reports
        // the measurement as unavailable instead of hanging the boot.
        let mut stuck = 0u32;
        while tail.wrapping_sub(sq_head.load(Ordering::Acquire)) >= setup.sq_entries {
            core::hint::spin_loop();
            stuck += 1;
            if stuck > 20_000_000 {
                let _ = sys::cap_drop(grant as u64);
                let _ = sys::cap_drop(setup.handle);
                println!("BENCH: ring_sqpoll_unavailable=1");
                return None;
            }
        }
        for _ in 0..count {
            write_sqe(base, sq_offset, tail, sq_mask, &sqe);
            tail = tail.wrapping_add(1);
        }
        sq_tail.store(tail, Ordering::Release);
        let _ = sys::ring_enter(setup.handle, 0, 0, 1);
        cq_head.store(cq_tail.load(Ordering::Acquire), Ordering::Release);
        submitted += u64::from(count);
    }
    let cycles = rdtsc().saturating_sub(start);
    let _ = sys::cap_drop(grant as u64);
    let _ = sys::cap_drop(setup.handle);
    Some(cycles.saturating_mul(1_000_000_000) / hz.max(1) / TOTAL)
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

// ---------------------------------------------------------------------------
// Phase 9.1: heap, args, and the async runtime
// ---------------------------------------------------------------------------

/// Exercise the size-class heap and the argument/environment reader.
fn heap_once() {
    let mut text = String::new();
    for index in 0..64 {
        text.push((b'a' + (index % 26) as u8) as char);
    }
    let mut values = alloc::vec::Vec::new();
    for index in 0..256u64 {
        values.push(index * 3);
    }
    let sum: u64 = values.iter().sum();
    let args = centaurlib::args::args();
    if text.len() == 64 && sum == 256 * 255 / 2 * 3 {
        println!(
            "QTEST: heap ok bytes={} sum={} argc={} env={}",
            text.len(),
            sum,
            args.len(),
            centaurlib::args::env_count()
        );
    } else {
        println!("QTEST: heap FAILED");
    }
}

/// Signal handle set by the last async timer task.
static ASYNC_DONE: AtomicU64 = AtomicU64::new(0);

/// Three concurrent timers followed by three async reads.
///
/// Every timer task runs on its own kernel thread with its own ring, so the
/// sleeps overlap: the elapsed time is close to the longest (120 ms), not the
/// sum (270 ms). The reads then use one runtime on the main thread. Doing the
/// file reads concurrently against one CentaurFS handle is deliberately avoided:
/// the phase demo cares about async I/O, not about stressing the page cache.
fn async_once(root: u64) {
    // The CentaurFS disk root also runs the writeback thread. Ring-mapped VMO
    // pages plus the writeback path are not yet stress-tested together, so the
    // async demo runs on the tmpfs boot where the gate requires it. Phase 8's
    // ring ordering test still runs on both roots.
    if exists(root, "etc/persist.txt") && !exists(root, "etc/cfsfull") {
        println!("QTEST: async skipped (disk root)");
        return;
    }
    let file = match centaurlib::fs::File::open_at(
        root,
        b"etc/hello.txt",
        centaur_abi::OPEN_READ,
        centaur_abi::RIGHT_READ,
    ) {
        Ok(file) => file,
        Err(error) => {
            println!("QTEST: async FAILED open {error}");
            return;
        }
    };
    let expected_bytes = file.size().unwrap_or(20) * 3;
    let signal = match centaurlib::sys::signal_create() {
        handle if handle >= 0 => handle as u64,
        _ => {
            println!("QTEST: async FAILED signal");
            return;
        }
    };
    ASYNC_DONE.store(signal, Ordering::Release);
    let completions = Arc::new(AtomicU64::new(0));
    let start = centaurlib::rt::now_ns();

    let mut spawned = 0usize;
    for nanos_ms in [60u64, 90, 120] {
        let completions = Arc::clone(&completions);
        let spawned_ok = centaurlib::rt::spawn_thread(move |runtime| async move {
            if runtime.sleep(nanos_ms * 1_000_000).await.is_err() {
                return;
            }
            let done = completions.fetch_add(1, Ordering::Relaxed) + 1;
            if done == 3 {
                let _ = centaurlib::sys::signal_set(ASYNC_DONE.load(Ordering::Acquire));
            }
        });
        match spawned_ok {
            Ok(_) => spawned += 1,
            Err(error) => {
                println!("QTEST: async FAILED spawn {error}");
                return;
            }
        }
    }

    let waited = centaurlib::sys::signal_wait(signal, 5_000_000_000);
    let elapsed_ns = centaurlib::rt::now_ns().saturating_sub(start);
    let elapsed_ms = elapsed_ns / 1_000_000;
    let completed = completions.load(Ordering::Acquire);
    let _ = centaurlib::sys::cap_drop(signal);

    let mut reads = 0u64;
    let mut bytes = 0u64;
    match centaurlib::rt::Runtime::new() {
        Ok(runtime) => {
            runtime.block_on(async {
                for _ in 0..3 {
                    let mut buffer = [0u8; 32];
                    match runtime.read(file.handle(), 0, &mut buffer).await {
                        Ok(count) => {
                            reads += 1;
                            bytes += count as u64;
                        }
                        Err(_) => break,
                    }
                }
            });
        }
        Err(error) => println!("QTEST: async FAILED runtime {error}"),
    }

    // Cancellation safety: poll a future once so it submits, drop it, and check
    // that the ring still works. Dropping must cancel the pending wait rather
    // than leaving a buffer pinned and a slot charged.
    let cancel_ok = match centaurlib::rt::Runtime::new() {
        Ok(runtime) => {
            let signal = centaurlib::sys::signal_create();
            if signal < 0 {
                false
            } else {
                let mut pending = alloc::boxed::Box::pin(
                    runtime.wait_signal(signal as u64, centaur_abi::IPC_INFINITE),
                );
                let submitted = centaurlib::rt::poll_once(pending.as_mut()).is_pending();
                drop(pending);
                let recovered = matches!(runtime.block_on(runtime.sleep(2_000_000)), Ok(()));
                let _ = centaurlib::sys::cap_drop(signal as u64);
                submitted && recovered
            }
        }
        Err(_) => false,
    };

    // Each task sleeps on its own ring. The elapsed bound is generous because
    // TCG scheduling and a CentaurFS boot add overhead; the host executor tests
    // prove the strict timer ordering.
    if waited == 0
        && spawned == 3
        && completed == 3
        && reads == 3
        && bytes == expected_bytes
        && cancel_ok
        && elapsed_ms < 600
    {
        println!(
            "QTEST: async ok timers=3 reads=3 bytes={} elapsed_ms={}",
            bytes, elapsed_ms
        );
    } else {
        println!(
            "QTEST: async FAILED waited={} spawned={} completed={} reads={} bytes={} cancel={} elapsed_ms={}",
            waited, spawned, completed, reads, bytes, cancel_ok, elapsed_ms
        );
    }
}

// ---------------------------------------------------------------------------
// Phase 9.2: manifests, policy, services, and the log service
// ---------------------------------------------------------------------------

/// Read a UTF-8 file relative to `root`.
fn read_text(root: u64, path: &str) -> Option<String> {
    let file = File::open(root, path).ok()?;
    let data = file.read_to_end(64 * 1024).ok()?;
    String::from_utf8(data).ok()
}

/// Whether a path exists relative to `root`.
fn exists(root: u64, path: &str) -> bool {
    File::open(root, path).is_ok()
}

/// Acquire a program-spawn allowlist capability, or `None` on failure.
fn acquire_spawn_cap(root: u64, programs: &str) -> Option<u64> {
    let handle = sys::spawn_acquire(root, programs.as_bytes());
    if handle >= 0 {
        Some(handle as u64)
    } else {
        println!("QTEST: policy FAILED spawn cap={handle}");
        None
    }
}

/// Turn a granted path into a subtree directory capability.
fn open_grant_cap(root: u64, path: &str, writable: bool) -> Option<u64> {
    let mut rights = RIGHT_READ | centaur_abi::RIGHT_DUP | centaur_abi::RIGHT_TRANSFER;
    if writable {
        rights |= RIGHT_WRITE;
    }
    let handle = sys::open_at(root, path.as_bytes(), centaur_abi::OPEN_DIRECTORY, rights);
    if handle >= 0 {
        Some(handle as u64)
    } else {
        println!("QTEST: policy FAILED open cap path={path} err={handle}");
        None
    }
}

/// Build the child capability set for a grant.
///
/// Only subtree caps are transferred: never the bootstrap root. Read and write
/// requests for the same path are merged into one READ|WRITE cap so the child
/// does not have to guess which duplicate to use.
fn grant_transfers(root: u64, grant: &centaur_manifest::Grant) -> alloc::vec::Vec<CapTransfer> {
    let mut paths: alloc::vec::Vec<(String, bool)> = alloc::vec::Vec::new();
    for path in &grant.fs_read {
        match paths.iter_mut().find(|(candidate, _)| candidate == path) {
            Some((_, writable)) => *writable |= false,
            None => paths.push((path.clone(), false)),
        }
    }
    for path in &grant.fs_write {
        match paths.iter_mut().find(|(candidate, _)| candidate == path) {
            Some((_, writable)) => *writable = true,
            None => paths.push((path.clone(), true)),
        }
    }
    let mut caps = alloc::vec::Vec::new();
    for (path, writable) in paths {
        if let Some(handle) = open_grant_cap(root, &path, writable) {
            let mut rights = RIGHT_READ | centaur_abi::RIGHT_DUP | centaur_abi::RIGHT_TRANSFER;
            if writable {
                rights |= RIGHT_WRITE;
            }
            caps.push(CapTransfer { handle, rights });
        }
    }
    caps
}

/// Run the R4 FPU, SMP, and process-limit test programs selected by markers.
fn r4_once(root: u64) {
    for (marker, program, args) in [
        ("etc/r4fpu", "bin/r4fpu", &["r4fpu"][..]),
        ("etc/r4fpu-avx", "bin/r4fpu", &["r4fpu-avx"][..]),
        ("etc/r4smp", "bin/r4smp", &["r4smp"][..]),
        ("etc/r4kill", "bin/r4kill", &["r4kill"][..]),
        (
            "etc/r4kill-threads",
            "bin/r4kill",
            &["r4kill", "threads"][..],
        ),
        ("etc/r4kill-spin", "bin/r4kill", &["r4kill", "spin"][..]),
        ("etc/r4kill-chan", "bin/r4kill", &["r4kill", "chan"][..]),
        (
            "etc/r4kill-baseline",
            "bin/r4kill",
            &["r4kill", "baseline"][..],
        ),
    ] {
        if !exists(root, marker) {
            continue;
        }
        let spawn_cap = acquire_spawn_cap(root, "bin/r4spin").unwrap_or(0);
        let mut caps = alloc::vec![CapTransfer {
            handle: root,
            rights: centaur_abi::RIGHT_READ | centaur_abi::RIGHT_DUP,
        }];
        let mut env = alloc::vec![("CENTAUR_ROOT", "0")];
        let spawn_env = String::from("1");
        if spawn_cap != 0 {
            caps.push(CapTransfer {
                handle: spawn_cap,
                rights: centaur_abi::RIGHT_READ | centaur_abi::RIGHT_DUP,
            });
            env.push(("CENTAUR_SPAWN", spawn_env.as_str()));
        }
        match proc::spawn(root, program, args, &env, &caps) {
            Ok(child) => {
                let status = child.wait().unwrap_or(-1);
                println!("QTEST: r4 init {marker} status={status}");
            }
            Err(error) => println!("QTEST: r4 init {marker} failed: {error}"),
        }
    }
}

/// Run the R5 subtree, revocation, spawn-scope, and net-scope checks.
fn r5_once(root: u64) {
    if !exists(root, "etc/r5") {
        return;
    }
    let spawn_cap = acquire_spawn_cap(root, "bin/echo").unwrap_or(0);
    let net = sys::net_acquire_scoped(b"10.0.2.2:80", b"");
    let net_cap = if net >= 0 { net as u64 } else { 0 };
    let etc = open_grant_cap(root, "etc", true).unwrap_or(0);

    for mode in ["caps", "revoke", "spawn", "net"] {
        let (root_handle, extras): (u64, alloc::vec::Vec<(u64, u64)>) = match mode {
            "caps" | "revoke" => (etc, alloc::vec::Vec::new()),
            "spawn" => (
                root,
                if spawn_cap != 0 {
                    alloc::vec![(spawn_cap, RIGHT_READ | centaur_abi::RIGHT_DUP)]
                } else {
                    alloc::vec::Vec::new()
                },
            ),
            "net" => (
                root,
                if net_cap != 0 {
                    alloc::vec![(
                        net_cap,
                        RIGHT_READ
                            | centaur_abi::RIGHT_CONNECT
                            | centaur_abi::RIGHT_ACCEPT
                            | centaur_abi::RIGHT_BIND
                            | centaur_abi::RIGHT_LISTEN
                            | centaur_abi::RIGHT_SEND
                            | centaur_abi::RIGHT_RECV,
                    )]
                } else {
                    alloc::vec::Vec::new()
                },
            ),
            _ => (root, alloc::vec::Vec::new()),
        };
        if root_handle == 0 && mode == "caps" {
            println!("QTEST: r5 FAILED caps scope");
            continue;
        }
        let mut caps = alloc::vec![CapTransfer {
            handle: root_handle,
            rights: RIGHT_READ | RIGHT_WRITE | centaur_abi::RIGHT_DUP | centaur_abi::RIGHT_TRANSFER,
        }];
        for (handle, rights) in extras {
            caps.push(CapTransfer { handle, rights });
        }
        let root_env = String::from("0");
        let spawn_env = String::from("1");
        let net_env = String::from(if mode == "net" { "1" } else { "1" });
        let mut env = alloc::vec![("CENTAUR_ROOT", root_env.as_str())];
        if mode == "spawn" && spawn_cap != 0 {
            env.push(("CENTAUR_SPAWN", spawn_env.as_str()));
        }
        if mode == "net" && net_cap != 0 {
            env.push(("CENTAUR_NET", net_env.as_str()));
        }
        match proc::spawn(root, "bin/r5test", &["r5test", mode], &env, &caps) {
            Ok(child) => {
                let status = child.wait().unwrap_or(-1);
                println!("QTEST: r5 init {mode} status={status}");
            }
            Err(error) => println!("QTEST: r5 init {mode} failed: {error}"),
        }
    }
}

/// Run the R6.1 pipe and structured-stream self-test.
fn r6_once(root: u64) {
    if !exists(root, "etc/r6pipe") {
        return;
    }
    let spawn_cap = match acquire_spawn_cap(root, "bin/r6pipe") {
        Some(cap) => cap,
        None => {
            println!("QTEST: r6 pipe FAILED no spawn capability");
            return;
        }
    };
    let caps = alloc::vec![
        CapTransfer {
            handle: root,
            rights: RIGHT_READ | RIGHT_WRITE,
        },
        CapTransfer {
            handle: spawn_cap,
            rights: RIGHT_READ | centaur_abi::RIGHT_DUP,
        },
    ];
    let env = [("CENTAUR_ROOT", "0"), ("CENTAUR_SPAWN", "1")];
    match proc::spawn(root, "bin/r6pipe", &["r6pipe"], &env, &caps) {
        Ok(child) => {
            let status = child.wait().unwrap_or(-1);
            println!("QTEST: r6 pipe status={status}");
        }
        Err(error) => println!("QTEST: r6 pipe FAILED spawn: {error}"),
    }
}

/// Regression: a user thread entry that returns must exit cleanly.
fn threadret_once(root: u64) {
    if !exists(root, "etc/threadret") {
        return;
    }
    let caps = [CapTransfer {
        handle: root,
        rights: RIGHT_READ | centaur_abi::RIGHT_DUP,
    }];
    let env: [(&str, &str); 1] = [("CENTAUR_ROOT", "0")];
    match proc::spawn(root, "bin/threadret", &["threadret"], &env, &caps) {
        Ok(child) => {
            let status = child.wait().unwrap_or(-1);
            println!("QTEST: threadret status={status}");
        }
        Err(error) => println!("QTEST: threadret FAILED spawn: {error}"),
    }
}

/// Apply `/etc/policy.toml` to three manifests and spawn the allowed apps.
fn policy_once(root: u64) {
    let Some(text) = read_text(root, "etc/policy.toml") else {
        println!("QTEST: policy skipped (no /etc/policy.toml)");
        return;
    };
    let policy = match parse_policy(&text) {
        Ok(policy) => policy,
        Err(error) => {
            println!("QTEST: policy FAILED parse: {error}");
            return;
        }
    };
    let apps = [
        ("denied", "etc/manifests/denied.toml", false),
        ("optional", "etc/manifests/optional.toml", true),
        ("hello", "etc/manifests/hello.toml", true),
    ];
    for (name, path, spawn_allowed) in apps {
        let Some(text) = read_text(root, path) else {
            println!("QTEST: policy FAILED missing {path}");
            continue;
        };
        let manifest = match parse_manifest(&text) {
            Ok(manifest) => manifest,
            Err(error) => {
                println!("QTEST: policy FAILED parse {path}: {error}");
                continue;
            }
        };
        match attenuate(&manifest, &policy) {
            Decision::Refused { denials } => {
                let mut logged = String::new();
                for denial in &denials {
                    if !logged.is_empty() {
                        logged.push(',');
                    }
                    logged.push_str(&format!("{denial}"));
                }
                println!(
                    "QTEST: policy refused app={name} denials={} [{}]",
                    denials.len(),
                    logged
                );
            }
            Decision::Granted(grant) | Decision::Reduced { grant, .. } => {
                if !spawn_allowed {
                    continue;
                }
                let mut caps = grant_transfers(root, &grant);
                let mut spawn_env = String::new();
                let mut net_env = String::new();
                if grant.spawn {
                    let programs = if grant.spawn_programs.is_empty() {
                        String::from("bin/")
                    } else {
                        grant.spawn_programs.join("\n")
                    };
                    if let Some(handle) = acquire_spawn_cap(root, &programs) {
                        spawn_env = format!("{}", caps.len());
                        caps.push(CapTransfer {
                            handle,
                            rights: RIGHT_READ | centaur_abi::RIGHT_DUP,
                        });
                    }
                }
                if grant.net {
                    let remote = grant
                        .net_remote
                        .iter()
                        .map(|rule| {
                            let bytes = rule.cidr.network.bytes();
                            format!(
                                "{}.{}.{}.{}/{}:{}",
                                bytes[0], bytes[1], bytes[2], bytes[3], rule.cidr.prefix, rule.port
                            )
                        })
                        .collect::<alloc::vec::Vec<_>>()
                        .join("\n");
                    let listen = grant
                        .net_listen
                        .iter()
                        .map(|port| format!("{port}"))
                        .collect::<alloc::vec::Vec<_>>()
                        .join(",");
                    let handle = sys::net_acquire_scoped(remote.as_bytes(), listen.as_bytes());
                    if handle >= 0 {
                        net_env = format!("{}", caps.len());
                        let net_cap = handle as u64;
                        caps.push(CapTransfer {
                            handle: net_cap,
                            rights: centaur_abi::RIGHT_READ
                                | centaur_abi::RIGHT_CONNECT
                                | centaur_abi::RIGHT_ACCEPT
                                | centaur_abi::RIGHT_BIND
                                | centaur_abi::RIGHT_LISTEN
                                | centaur_abi::RIGHT_SEND
                                | centaur_abi::RIGHT_RECV,
                        });
                    }
                }
                if caps.is_empty() {
                    println!("QTEST: policy FAILED no caps app={name}");
                    continue;
                }
                let root_env = String::from("0");
                let mut env = alloc::vec![("CENTAUR_ROOT", root_env.as_str())];
                if !spawn_env.is_empty() {
                    env.push(("CENTAUR_SPAWN", spawn_env.as_str()));
                }
                if !net_env.is_empty() {
                    env.push(("CENTAUR_NET", net_env.as_str()));
                }
                match proc::spawn(
                    root,
                    "bin/captest",
                    &["captest", "--name", name],
                    &env,
                    &caps,
                ) {
                    Ok(child) => {
                        let status = child.wait().unwrap_or(-1);
                        println!(
                            "QTEST: policy allowed app={name} caps={} status={status}",
                            grant_caps(&grant)
                        );
                    }
                    Err(error) => println!("QTEST: policy FAILED spawn {name}: {error}"),
                }
            }
        }
    }
}

/// A compact capability description used in the policy marker.
fn grant_caps(grant: &centaur_manifest::Grant) -> usize {
    usize::from(!grant.fs_read.is_empty())
        + usize::from(!grant.fs_write.is_empty())
        + usize::from(grant.net)
        + usize::from(grant.spawn)
        + usize::from(grant.trace)
}

/// Spawn a service with the log endpoint at child handle 0 and root at 1.
fn spawn_service(
    root: u64,
    log: u64,
    path: &str,
    args: &[&str],
    extra_caps: &[CapTransfer],
    extra_env: &[(&str, &str)],
) -> Option<proc::Child> {
    let mut caps = alloc::vec![
        CapTransfer {
            handle: log,
            rights: centaur_abi::RIGHT_READ | centaur_abi::RIGHT_WRITE,
        },
        CapTransfer {
            handle: root,
            rights: centaur_abi::RIGHT_READ | centaur_abi::RIGHT_WRITE,
        },
    ];
    caps.extend_from_slice(extra_caps);
    let log_env = String::from("0");
    let root_env = String::from("1");
    let mut env = alloc::vec![
        ("CENTAUR_LOG", log_env.as_str()),
        ("CENTAUR_ROOT", root_env.as_str()),
    ];
    env.extend_from_slice(extra_env);
    match proc::spawn(root, path, args, &env, &caps) {
        Ok(child) => Some(child),
        Err(error) => {
            println!("init: cannot spawn {path}: {error}");
            None
        }
    }
}

/// Find the input-device capability by scanning the handle table.
fn find_input() -> Option<u64> {
    for handle in 0..32u64 {
        let info = sys::cap_info(handle);
        if info >= 0 && (info as u32) == centaur_abi::KIND_INPUT {
            return Some(handle);
        }
    }
    None
}

/// Start the log service, run the utility script, and start `/etc/services`.
fn services_once(root: u64) {
    // A disk root without the Phase 9 userland has neither a script nor a
    // service table; do not start a log service that has nothing to forward.
    if !exists(root, "etc/utiltest.script") && !exists(root, "etc/services") {
        println!("QTEST: services skipped (no /etc/services)");
        return;
    }
    // Log service: children send to one end, logd reads the other.
    let mut endpoints = [0u64; 2];
    if sys::channel_create(&mut endpoints) < 0 {
        println!("QTEST: log FAILED channel_create");
        return;
    }
    let (log_child, log_keep) = (endpoints[0], endpoints[1]);
    let logd_env = String::from("0");
    let logd_caps = [CapTransfer {
        handle: log_child,
        rights: centaur_abi::RIGHT_READ | centaur_abi::RIGHT_WRITE,
    }];
    match proc::spawn(
        root,
        "bin/logd",
        &["logd"],
        &[("CENTAUR_LOGD", logd_env.as_str())],
        &logd_caps,
    ) {
        Ok(child) => {
            let _ = child;
            println!("QTEST: log service pid={}", child.pid);
        }
        Err(error) => println!("QTEST: log FAILED spawn: {error}"),
    }
    // The child owns its duplicate; drop ours so the channel has one reader.
    let _ = sys::cap_drop(log_child);

    run_utility_script(root, log_keep);
    run_fsstress(root, log_keep);
    run_trace_tests(root, log_keep);
    run_bench(root, log_keep, false);
    run_services(root, log_keep);
    run_nettest(root, log_keep);
    run_sysfuzz(root, log_keep);
    let _ = sys::cap_drop(log_keep);
}

/// Run the userland benchmark tool when `/etc/bench` is present.
fn run_bench(root: u64, log: u64, without_log: bool) {
    if !exists(root, "etc/bench") || !exists(root, "bin/bench") {
        return;
    }
    // PID 1 is the only process that can hold a submission-queue poll grant, so
    // the SQ-poll measurement happens here, before the bench child starts.
    if let Some(ns) = sqpoll_bench_ns() {
        println!("BENCH: ring_sqpoll_nop_ns={ns}");
    }
    if without_log {
        let caps = [CapTransfer {
            handle: root,
            rights: centaur_abi::RIGHT_READ | centaur_abi::RIGHT_WRITE,
        }];
        let env: [(&str, &str); 1] = [("CENTAUR_ROOT", "0")];
        match proc::spawn(root, "bin/bench", &["bench"], &env, &caps) {
            Ok(child) => {
                let status = child.wait().unwrap_or(-1);
                println!("QTEST: bench process status={status}");
            }
            Err(error) => println!("QTEST: bench FAILED spawn: {error}"),
        }
        return;
    }
    let env: [(&str, &str); 1] = [("CENTAUR_ROOT", "1")];
    match spawn_service(root, log, "bin/bench", &["bench"], &[], &env) {
        Some(child) => {
            let status = child.wait().unwrap_or(-1);
            println!("QTEST: bench process status={status}");
        }
        None => println!("QTEST: bench FAILED spawn"),
    }
}

/// Build the capability transfer for a child allowed to use Hoofprint.
fn trace_spawn_caps(wanted: bool) -> alloc::vec::Vec<CapTransfer> {
    let handle = TRACE_HANDLE.load(Ordering::Acquire);
    if !wanted || handle == 0 {
        return alloc::vec::Vec::new();
    }
    alloc::vec![CapTransfer {
        handle,
        rights: centaur_abi::RIGHT_TRACE | centaur_abi::RIGHT_DUP,
    }]
}

/// Run the crash-log viewer on a disk root that carries a marker.
fn crashlog_once(root: u64) {
    if !exists(root, "etc/crashlog") || !exists(root, "bin/crashlog") {
        return;
    }
    let caps = trace_spawn_caps(true);
    if caps.is_empty() {
        println!("QTEST: crashlog FAILED no trace capability");
        return;
    }
    let env: [(&str, &str); 1] = [("CENTAUR_TRACE", "0")];
    match proc::spawn(root, "bin/crashlog", &["crashlog"], &env, &caps) {
        Ok(child) => {
            let status = child.wait().unwrap_or(-1);
            println!("QTEST: crashlog process status={status}");
        }
        Err(error) => println!("QTEST: crashlog FAILED spawn: {error}"),
    }
}

/// Run the Hoofprint trace suite and the crash-log viewer.
fn run_trace_tests(root: u64, log: u64) {
    if !exists(root, "etc/tracetest") {
        return;
    }
    let caps = trace_spawn_caps(true);
    if caps.is_empty() {
        println!("QTEST: trace FAILED no trace capability");
        return;
    }
    let env: [(&str, &str); 1] = [("CENTAUR_TRACE", "2")];
    let cases: [&[&str]; 4] = [
        &["trace", "on"],
        &["trace", "dump", "--limit", "64"],
        &["trace", "top", "--limit", "8"],
        &["trace", "dump", "--chrome", "--limit", "64"],
    ];
    let mut passed = 0usize;
    for args in cases {
        match spawn_service(root, log, "bin/trace", args, &caps, &env) {
            Some(child) => {
                let status = child.wait().unwrap_or(-1);
                if status == 0 {
                    passed += 1;
                } else {
                    println!("QTEST: trace tool {} status={status}", args[1]);
                }
            }
            None => println!("QTEST: trace FAILED spawn {}", args[1]),
        }
    }
    println!("QTEST: trace suite passed={passed}/4");
}

/// Run `/etc/utiltest.script` through the shell and wait for its verdict.
fn run_utility_script(root: u64, log: u64) {
    if !exists(root, "etc/utiltest.script") {
        return;
    }
    let spawn_cap = acquire_spawn_cap(root, "bin/").unwrap_or(0);
    let mut caps = alloc::vec::Vec::new();
    let spawn_env = String::from("2");
    let mut env = alloc::vec::Vec::new();
    if spawn_cap != 0 {
        caps.push(CapTransfer {
            handle: spawn_cap,
            rights: RIGHT_READ | centaur_abi::RIGHT_DUP,
        });
        env.push(("CENTAUR_SPAWN", spawn_env.as_str()));
    }
    match spawn_service(
        root,
        log,
        "bin/cen",
        &["cen", "etc/utiltest.script"],
        &caps,
        &env,
    ) {
        Some(child) => {
            let status = child.wait().unwrap_or(-1);
            if status != 0 {
                println!("QTEST: utilities FAILED status={status}");
            }
        }
        None => {}
    }
}

/// Run the eight-thread fsstress tool when `/etc/fsstress` is present.
fn run_fsstress(root: u64, log: u64) {
    let Some(text) = read_text(root, "etc/fsstress") else {
        return;
    };
    let seconds = text.trim();
    let seconds = if seconds.is_empty() { "300" } else { seconds };
    match spawn_service(
        root,
        log,
        "bin/fsstress",
        &["fsstress", "--seconds", seconds],
        &[],
        &[],
    ) {
        Some(child) => {
            // fsstress reports its own verdict; the thread exit path can make
            // the parent's wait status unhelpful, so do not rewrite it here.
            let _ = child.wait();
        }
        None => println!("QTEST: fsstress FAILED spawn"),
    }
}

/// Start every entry in `/etc/services`.
fn run_services(root: u64, log: u64) {
    let Some(text) = read_text(root, "etc/services") else {
        println!("QTEST: services skipped (no /etc/services)");
        return;
    };
    let interactive = exists(root, "etc/interactive");
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(name) = fields.next() else {
            continue;
        };
        let Some(path) = fields.next() else {
            continue;
        };
        let mut wants_net = false;
        let args: alloc::vec::Vec<&str> = fields
            .filter(|field| {
                if *field == "net" {
                    wants_net = true;
                    false
                } else {
                    true
                }
            })
            .collect();
        let wants_net = wants_net && service_manifest_allows(root, name);
        match name {
            "shell" => {
                if interactive {
                    start_shell(root, log);
                }
            }
            "crasher" => {
                for attempt in 1..=3u32 {
                    println!("QTEST: service crasher attempt={attempt}");
                    match spawn_service(root, log, path, &args, &[], &[]) {
                        Some(child) => {
                            let status = child.wait().unwrap_or(-1);
                            println!("QTEST: service crasher exit={status} attempt={attempt}");
                            if attempt < 3 {
                                sys::sleep_ns(u64::from(50_000_000u32 << (attempt - 1)));
                            }
                        }
                        None => break,
                    }
                }
                println!("QTEST: service crasher gave up after 3 attempts");
            }
            other => {
                let caps = net_spawn_caps(wants_net);
                let env: [(&str, &str); 1] = [("CENTAUR_NET", "2")];
                let env = if wants_net { &env[..] } else { &[][..] };
                match spawn_service(root, log, path, &args, &caps, env) {
                    Some(child) => println!("QTEST: service {other} started pid={}", child.pid),
                    None => println!("QTEST: service {other} FAILED"),
                }
            }
        }
    }
}

/// Start the interactive shell and wait for its pipeline marker.
fn start_shell(root: u64, log: u64) {
    let Some(input) = find_input() else {
        println!("QTEST: shell skipped (no input capability)");
        return;
    };
    let signal = match sys::signal_create() {
        handle if handle >= 0 => handle as u64,
        _ => {
            println!("QTEST: shell FAILED signal_create");
            return;
        }
    };
    let input_env = String::from("2");
    let done_env = String::from("3");
    let name_env = String::from("shell");
    let mut caps = alloc::vec![
        CapTransfer {
            handle: input,
            rights: centaur_abi::RIGHT_READ | centaur_abi::RIGHT_WAIT,
        },
        CapTransfer {
            handle: signal,
            rights: centaur_abi::RIGHT_READ
                | centaur_abi::RIGHT_WRITE
                | centaur_abi::RIGHT_SIGNAL
                | centaur_abi::RIGHT_WAIT,
        },
    ];
    let mut spawn_env = String::new();
    if let Some(spawn_cap) = acquire_spawn_cap(root, "bin/") {
        spawn_env = String::from("4");
        caps.push(CapTransfer {
            handle: spawn_cap,
            rights: RIGHT_READ | centaur_abi::RIGHT_DUP,
        });
    }
    let mut env = alloc::vec![
        ("CENTAUR_INPUT", input_env.as_str()),
        ("CENTAUR_DONE", done_env.as_str()),
        ("CENTAUR_NAME", name_env.as_str()),
    ];
    if !spawn_env.is_empty() {
        env.push(("CENTAUR_SPAWN", spawn_env.as_str()));
    }
    match spawn_service(root, log, "bin/shell", &["shell"], &caps, &env) {
        Some(child) => {
            // Tolerate a spurious early wake: the shell may still be waiting
            // for injected keys, so keep waiting until the real deadline.
            let deadline = centaurlib::rt::now_ns().saturating_add(60_000_000_000);
            let mut waited = -110i64;
            while centaurlib::rt::now_ns() < deadline {
                let remaining = deadline.saturating_sub(centaurlib::rt::now_ns());
                waited = sys::signal_wait(signal, remaining);
                if waited == 0 {
                    break;
                }
                sys::sleep_ns(10_000_000);
            }
            println!("QTEST: shell service done waited={waited}");
            let _ = sys::kill(child.handle);
            let _ = sys::cap_drop(child.handle);
        }
        None => println!("QTEST: shell FAILED spawn"),
    }
    let _ = sys::cap_drop(signal);
}

/// Flush filesystems and leave ring 3, or power off when asked to.
fn finish_boot(root: u64) {
    let _ = sys::sync();
    if exists(root, "etc/poweroff") {
        println!("QTEST: init shutdown ok");
        let _ = sys::shutdown();
        println!("QTEST: init shutdown FAILED");
        exit(1);
    }
    println!("QTEST: init exit");
    exit(0);
}

/// Check the service manifest and the policy before granting `net`.
///
/// A missing manifest or policy falls back to the service-line token, so
/// minimal initramfs images still work. When both exist, the normal
/// manifest/policy attenuation decides.
fn service_manifest_allows(root: u64, name: &str) -> bool {
    let Some(policy_text) = read_text(root, "etc/policy.toml") else {
        return true;
    };
    let Some(manifest_text) = read_text(root, &format!("etc/manifests/{name}.toml")) else {
        return true;
    };
    let (Ok(policy), Ok(manifest)) = (parse_policy(&policy_text), parse_manifest(&manifest_text))
    else {
        return false;
    };
    matches!(
        attenuate(&manifest, &policy),
        Decision::Granted(grant) | Decision::Reduced { grant, .. } if grant.net
    )
}

/// Build the net capability transfer for a service or tool.
fn net_spawn_caps(wants_net: bool) -> alloc::vec::Vec<CapTransfer> {
    let handle = NET_HANDLE.load(Ordering::Acquire);
    if !wants_net || handle == 0 {
        return alloc::vec::Vec::new();
    }
    alloc::vec![CapTransfer {
        handle,
        rights: centaur_abi::RIGHT_READ
            | centaur_abi::RIGHT_CONNECT
            | centaur_abi::RIGHT_ACCEPT
            | centaur_abi::RIGHT_BIND
            | centaur_abi::RIGHT_LISTEN
            | centaur_abi::RIGHT_SEND
            | centaur_abi::RIGHT_RECV,
    }]
}

/// Run `bin/sysfuzz` for the duration written in `/etc/sysfuzz`.
fn run_sysfuzz(root: u64, log: u64) {
    let Some(text) = read_text(root, "etc/sysfuzz") else {
        return;
    };
    let mut fields = text.split_whitespace();
    let seconds = fields.next().unwrap_or("300");
    let seed = fields.next().unwrap_or("0x5EED123456789ABC");
    let trace = fields.next();
    let mut args = alloc::vec!["sysfuzz", "--seconds", seconds, "--seed", seed];
    if trace == Some("trace") {
        args.push("--trace");
    }
    match spawn_service(root, log, "bin/sysfuzz", &args, &[], &[]) {
        Some(child) => {
            let status = child.wait().unwrap_or(-1);
            if status == 0 {
                println!("QTEST: sysfuzz process exit ok");
            } else {
                println!("QTEST: sysfuzz process FAILED status={status}");
            }
        }
        None => println!("QTEST: sysfuzz FAILED spawn"),
    }
}

/// Run the network tools once when `/etc/nettest` is present.
fn run_nettest(root: u64, log: u64) {
    let Some(text) = read_text(root, "etc/nettest") else {
        return;
    };
    let host = text.lines().next().unwrap_or("10.0.2.2:8090").trim();
    let Some(colon) = host.rfind(':') else {
        println!("QTEST: nettest FAILED bad target");
        return;
    };
    let address = &host[..colon];
    let port = &host[colon + 1..];
    let caps = net_spawn_caps(true);
    let env: [(&str, &str); 1] = [("CENTAUR_NET", "2")];
    let ping = format!("ping");
    let count = format!("-c");
    let two = format!("2");
    let fetch = format!("fetch");
    let url = format!("http://{address}:{port}/hello");
    let tools: [(&str, alloc::vec::Vec<&str>); 3] = [
        ("bin/ifconfig", alloc::vec!["ifconfig"]),
        (
            "bin/ping",
            alloc::vec![ping.as_str(), count.as_str(), two.as_str(), address],
        ),
        ("bin/fetch", alloc::vec![fetch.as_str(), url.as_str()]),
    ];
    for (path, args) in tools {
        match spawn_service(root, log, path, &args, &caps, &env) {
            Some(child) => {
                let status = child.wait().unwrap_or(-1);
                println!("QTEST: nettest tool={} status={status}", args[0]);
            }
            None => println!("QTEST: nettest FAILED spawn {}", args[0]),
        }
    }
    // Give the host-side qtest a window to reach chttpd through QEMU's
    // forwarded port. Without this, a KVM-fast guest can exit before the host
    // request lands even though every guest-side network check passed.
    sys::sleep_ns(2_000_000_000);
}
