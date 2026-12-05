//! `threadret` — regression test for a user thread entry that returns.
//!
//! The kernel must install a valid return address on a new thread's stack. A
//! missing return address used to pop the `argc` word (zero) and fault at
//! address zero, killing the whole process.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU64, Ordering};

use centaurlib::println;

/// Set by the worker immediately before it returns.
static RETURNED: AtomicU64 = AtomicU64::new(0);

extern "C" fn worker() {
    RETURNED.store(1, Ordering::Release);
}

#[no_mangle]
extern "C" fn user_main() {
    println!("QTEST: threadret start");
    if let Err(error) = centaurlib::thread::spawn(worker) {
        println!("QTEST: threadret FAILED spawn {error}");
        centaurlib::exit(1);
    }

    let deadline = centaurlib::rt::now_ns().saturating_add(2_000_000_000);
    while RETURNED.load(Ordering::Acquire) == 0 && centaurlib::rt::now_ns() < deadline {
        centaurlib::thread::yield_now();
    }
    if RETURNED.load(Ordering::Acquire) != 0 {
        println!("QTEST: thread return ok");
    } else {
        println!("QTEST: thread return FAILED timeout");
        centaurlib::exit(1);
    }
}
