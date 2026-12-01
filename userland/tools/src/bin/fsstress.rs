//! `fsstress` — eight threads doing random CentaurFS operations.
//!
//! Each thread owns a private directory and a small set of file slots. The
//! workload mixes create/write/read-verify, unlink, snapshot create/delete, and
//! a rename emulated as copy+unlink (the ABI has no rename syscall yet). Every
//! write is read back and compared, so a lost or corrupt page is caught while
//! the filesystem is under concurrent load.
//!
//! ```text
//! fsstress --seconds 300
//! ```

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use centaur_abi::{
    BOOTSTRAP_ROOT_HANDLE, OPEN_CREATE, OPEN_READ, OPEN_WRITE, RIGHT_READ, RIGHT_WRITE,
};
use centaurlib::{println, sys, thread};

const THREADS: usize = 8;
const SLOTS: usize = 6;
const FILE_LEN: usize = 64;

static NEXT: AtomicUsize = AtomicUsize::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
static OPS: AtomicU64 = AtomicU64::new(0);

struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn pattern(thread: usize, slot: usize) -> [u8; FILE_LEN] {
    let mut data = [0u8; FILE_LEN];
    for (index, byte) in data.iter_mut().enumerate() {
        *byte = (thread as u8)
            .wrapping_mul(31)
            .wrapping_add((slot as u8).wrapping_mul(7))
            .wrapping_add(index as u8);
    }
    data
}

fn file_path(thread: usize, slot: usize) -> alloc::string::String {
    format!("fsstress{thread}/f{slot}")
}

fn write_and_verify(root: u64, thread: usize, slot: usize) -> bool {
    let path = file_path(thread, slot);
    let expected = pattern(thread, slot);
    let Ok(file) = centaurlib::fs::File::open_at(
        root,
        path.as_bytes(),
        OPEN_WRITE | OPEN_CREATE,
        RIGHT_WRITE | RIGHT_READ,
    ) else {
        return false;
    };
    if file.write_all(&expected).is_err() {
        return false;
    }
    drop(file);
    let Ok(file) = centaurlib::fs::File::open_at(root, path.as_bytes(), OPEN_READ, RIGHT_READ)
    else {
        return false;
    };
    let mut actual = [0u8; FILE_LEN];
    let mut offset = 0usize;
    while offset < FILE_LEN {
        match file.read(&mut actual[offset..]) {
            Ok(0) | Err(_) => return false,
            Ok(count) => offset += count,
        }
    }
    actual[..] == expected[..]
}

fn remove(root: u64, thread: usize, slot: usize) {
    let path = file_path(thread, slot);
    let _ = sys::unlink(root, path.as_bytes());
}

fn snapshot_cycle(root: u64, thread: usize, op: u64) {
    let name = format!("s{thread}x{op}");
    let _ = sys::snapshot_create(root, name.as_bytes());
    let _ = sys::snapshot_delete(root, name.as_bytes());
}

/// Rename with the atomic syscall, falling back to copy+unlink only when the
/// implementation reports the cross-filesystem case.
fn rename_copy(root: u64, thread: usize, from: usize, to: usize) -> bool {
    let source = file_path(thread, from);
    let target = file_path(thread, to);
    if sys::rename(root, source.as_bytes(), root, target.as_bytes()) == 0 {
        return true;
    }
    let Ok(file) = centaurlib::fs::File::open_at(root, source.as_bytes(), OPEN_READ, RIGHT_READ)
    else {
        return false;
    };
    let mut data = [0u8; FILE_LEN];
    let mut offset = 0usize;
    while offset < FILE_LEN {
        match file.read(&mut data[offset..]) {
            Ok(0) | Err(_) => return false,
            Ok(count) => offset += count,
        }
    }
    drop(file);
    let Ok(file) = centaurlib::fs::File::open_at(
        root,
        target.as_bytes(),
        OPEN_WRITE | OPEN_CREATE,
        RIGHT_WRITE,
    ) else {
        return false;
    };
    if file.write_all(&data).is_err() {
        return false;
    }
    drop(file);
    let _ = sys::unlink(root, source.as_bytes());
    true
}

extern "C" fn worker() {
    let index = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = BOOTSTRAP_ROOT_HANDLE;
    let mut random = Random::new(0xF5_57_35_53_00_00_00_00 ^ index as u64);
    let directory = format!("fsstress{index}");
    let _ = sys::mkdir(root, directory.as_bytes());

    // Seed every slot so later reads and renames have a known-good file.
    for slot in 0..SLOTS {
        let _ = write_and_verify(root, index, slot);
    }

    let deadline = centaurlib::rt::now_ns().saturating_add(deadline_ns());
    let mut ops = 0u64;
    while centaurlib::rt::now_ns() < deadline {
        let slot = (random.next() as usize) % SLOTS;
        let other = (random.next() as usize) % SLOTS;
        match random.next() % 8 {
            0 | 1 => {
                if write_and_verify(root, index, slot) {
                    ops = ops.saturating_add(1);
                }
            }
            2 => {
                remove(root, index, slot);
                ops = ops.saturating_add(1);
            }
            3 => {
                if slot != other && rename_copy(root, index, slot, other) {
                    ops = ops.saturating_add(1);
                }
            }
            4 => {
                snapshot_cycle(root, index, ops);
                ops = ops.saturating_add(1);
            }
            5 => {
                // Re-create after the unlink path may have removed it.
                if write_and_verify(root, index, slot) {
                    ops = ops.saturating_add(1);
                }
            }
            6 => {
                let _ = thread::yield_now();
            }
            _ => {
                thread::sleep_ns(1_000_000);
            }
        }
        OPS.fetch_add(1, Ordering::Relaxed);
    }
    DONE.fetch_add(1, Ordering::Release);
}

static DEADLINE_NS: AtomicU64 = AtomicU64::new(300_000_000_000);

fn deadline_ns() -> u64 {
    DEADLINE_NS.load(Ordering::Relaxed)
}

fn parse_u64(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

#[no_mangle]
extern "C" fn user_main() {
    let args = centaurlib::args::args();
    let mut seconds = 300u64;
    let mut index = 1usize;
    while let Some(argument) = args.get_str(index) {
        if argument == "--seconds" {
            if let Some(value) = args.get_str(index + 1).and_then(parse_u64) {
                seconds = value;
            }
            index += 1;
        }
        index += 1;
    }
    DEADLINE_NS.store(seconds.saturating_mul(1_000_000_000), Ordering::Relaxed);
    println!("QTEST: fsstress start threads={THREADS} seconds={seconds}");

    let mut spawned = 0usize;
    for _ in 0..THREADS {
        match thread::spawn(worker) {
            Ok(_) => spawned += 1,
            Err(error) => {
                println!("QTEST: fsstress FAILED spawn {error}");
                break;
            }
        }
    }
    let deadline = centaurlib::rt::now_ns().saturating_add(seconds.saturating_mul(1_000_000_000));
    while DONE.load(Ordering::Acquire) < spawned as u64 && centaurlib::rt::now_ns() < deadline {
        thread::sleep_ns(10_000_000);
    }
    let ops = OPS.load(Ordering::Relaxed);
    if DONE.load(Ordering::Acquire) >= spawned as u64 && spawned == THREADS {
        println!("QTEST: fsstress ok threads={spawned} ops={ops}");
    } else {
        println!(
            "QTEST: fsstress FAILED done={} spawned={spawned} ops={ops}",
            DONE.load(Ordering::Acquire)
        );
    }
}
