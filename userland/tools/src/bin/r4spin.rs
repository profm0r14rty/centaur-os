//! R4.3 kill target: spin forever, block in `channel_recv`, or exit at once.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use centaurlib::println;
use centaurlib::sys;

static CHANNEL: AtomicU64 = AtomicU64::new(0);
static WAIT_WORD: AtomicU32 = AtomicU32::new(0);

extern "C" fn spin_forever() {
    loop {
        core::hint::spin_loop();
    }
}

extern "C" fn blocked_receiver() {
    let handle = CHANNEL.load(Ordering::Acquire);
    let mut buffer = [0u8; 64];
    let mut handles = [0u64; 4];
    let _ = sys::channel_recv(handle, &mut buffer, &mut handles, 0);
    // A kill wakes the thread with EINTR; the kernel terminates it before it can
    // run again, so this line is only reached if the kill path regressed.
    println!("QTEST: r4spin receiver woke unexpectedly");
}

fn sleep_forever() -> ! {
    loop {
        sys::sleep_ns(1_000_000_000);
    }
}

#[no_mangle]
extern "C" fn user_main() {
    let mode = centaurlib::args::arg(1).unwrap_or("immediate");
    match mode {
        "spin" => {
            let id = sys::thread_create(
                spin_forever,
                1 << 1,
                centaurlib::thread::exit_trampoline as *const () as u64,
            );
            if id < 0 {
                centaurlib::exit(1);
            }
            println!("QTEST: r4spin spinning");
            sleep_forever();
        }
        "chan" => {
            let mut handles = [0u64; 2];
            if sys::channel_create(&mut handles) < 0 {
                centaurlib::exit(2);
            }
            CHANNEL.store(handles[0], Ordering::Release);
            let id = sys::thread_create(
                blocked_receiver,
                1 << 1,
                centaurlib::thread::exit_trampoline as *const () as u64,
            );
            if id < 0 {
                centaurlib::exit(3);
            }
            println!("QTEST: r4spin channel blocked");
            let _ = sys::wait_on(
                &WAIT_WORD as *const AtomicU32 as *const u32,
                0,
                centaur_abi::IPC_INFINITE,
            );
            sleep_forever();
        }
        _ => centaurlib::exit(0),
    }
}
