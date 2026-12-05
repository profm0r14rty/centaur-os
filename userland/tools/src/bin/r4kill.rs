//! R4.3 tests: per-process thread limit, kill of a spinning/blocked process, and
//! a 10k spawn/kill frame-baseline loop.

#![no_std]
#![no_main]

use core::sync::atomic::AtomicU32;

use centaurlib::println;
use centaurlib::{proc, sys};

const SPAWN_CYCLES: u64 = 10_000;
static BLOCK_WORD: AtomicU32 = AtomicU32::new(0);

extern "C" fn blocked_worker() {
    // Stay alive but off-CPU so the thread limit is reached without leaving
    // runnable spinners for the kill path to chase.
    let _ = sys::wait_on(
        &BLOCK_WORD as *const AtomicU32 as *const u32,
        0,
        centaur_abi::IPC_INFINITE,
    );
}

fn sleep_ms(milliseconds: u64) {
    sys::sleep_ns(milliseconds * 1_000_000);
}

fn spawn_spin(root: u64, mode: &str) -> Result<proc::Child, centaurlib::Error> {
    let cap = centaurlib::args::env_u64("CENTAUR_SPAWN").unwrap_or(0);
    proc::spawn_with_cap(
        root,
        "bin/r4spin",
        &["r4spin", mode],
        &[],
        &[],
        cap,
        "bin/r4spin",
    )
}

fn kill_child(mode: &str) -> bool {
    let root = centaurlib::fs::root_handle();
    let child = match spawn_spin(root, mode) {
        Ok(child) => child,
        Err(error) => {
            println!("QTEST: r4kill spawn {mode} failed: {error}");
            return false;
        }
    };
    sleep_ms(100);
    if sys::kill(child.handle) < 0 {
        println!("QTEST: r4kill kill {mode} failed");
        return false;
    }
    let status = child.wait().unwrap_or(1);
    let ok = status == -9;
    println!("QTEST: r4kill {mode} ok pid={} status={status}", child.pid);
    ok
}

fn thread_limit() -> bool {
    let mut count = 1u64; // the main thread
    let mut last_error = 0i64;
    for _ in 0..128 {
        let id = sys::thread_create(
            blocked_worker,
            0,
            centaurlib::thread::exit_trampoline as *const () as u64,
        );
        if id < 0 {
            last_error = id;
            break;
        }
        count += 1;
    }
    let ok = last_error == -(centaur_abi::Error::Enomem as i64) && count >= 2 && count < 128;
    println!("QTEST: r4kill threads count={count} err={last_error} ok={ok}");
    ok
}

fn baseline() -> bool {
    let root = centaurlib::fs::root_handle();
    // Warm the file/cache path so the measured baseline is steady state.
    for _ in 0..32 {
        match spawn_spin(root, "immediate") {
            Ok(child) => {
                let _ = child.wait();
            }
            Err(error) => {
                println!("QTEST: r4kill baseline warmup failed: {error}");
                return false;
            }
        }
    }
    let before = match sys::memory_info() {
        Some(info) => info.free_bytes,
        None => return false,
    };
    let mut completed = 0u64;
    for _ in 0..SPAWN_CYCLES {
        match spawn_spin(root, "immediate") {
            Ok(child) => match child.wait() {
                Ok(0) => completed += 1,
                Ok(status) => {
                    println!("QTEST: r4kill baseline child status={status}");
                    return false;
                }
                Err(error) => {
                    println!("QTEST: r4kill baseline wait failed: {error}");
                    return false;
                }
            },
            Err(error) => {
                println!("QTEST: r4kill baseline spawn failed at {completed}: {error}");
                return false;
            }
        }
    }
    let after = match sys::memory_info() {
        Some(info) => info.free_bytes,
        None => return false,
    };
    let delta = before.saturating_sub(after);
    let ok = completed == SPAWN_CYCLES && delta < 2 * 1024 * 1024;
    println!(
        "QTEST: r4kill baseline cycles={completed} before={before} after={after} delta={delta} ok={ok}"
    );
    ok
}

#[no_mangle]
extern "C" fn user_main() {
    let mode = centaurlib::args::arg(1).unwrap_or("all");
    let mut passed = true;
    match mode {
        "threads" => passed &= thread_limit(),
        "spin" => passed &= kill_child("spin"),
        "chan" => passed &= kill_child("chan"),
        "baseline" => passed &= baseline(),
        _ => {
            passed &= thread_limit();
            passed &= kill_child("spin");
            passed &= kill_child("chan");
            passed &= baseline();
        }
    }
    centaurlib::exit(if passed { 0 } else { 1 });
}
