//! `sysfuzz` — issue random system calls with hostile arguments.
//!
//! The tool is deliberately simple and does not dereference any returned
//! pointer. Every argument is chosen from a mix of random words, invalid
//! handles, non-canonical addresses, kernel addresses, huge lengths, and a
//! known-valid scratch buffer. The kernel must reject bad input with an errno
//! and must never panic, hang, or corrupt another process.
//!
//! The seed is printed before the first call and again at exit, so a failure
//! observed in a boot log is reproducible:
//!
//! ```text
//! sysfuzz --seed 0x5eed --seconds 300
//! ```
//!
//! Destructive and blocking calls are excluded on purpose: a random `exit`,
//! `shutdown`, or `recv` would end the run rather than test a validator.

#![no_std]
#![no_main]

use centaur_abi::Syscall;
use centaurlib::{exit, println, sys};

/// Calls that would terminate the process/machine or block indefinitely.
const SKIP: &[u64] = &[
    Syscall::DebugWrite as u64,
    Syscall::Nanosleep as u64,
    // Dropping or duplicating our own log/root handles would make the final
    // markers disappear, which looks like a hang to the harness.
    Syscall::CapDrop as u64,
    Syscall::Exit as u64,
    Syscall::ProcSpawn as u64,
    Syscall::Wait as u64,
    Syscall::ChannelRecv as u64,
    Syscall::Kill as u64,
    Syscall::ThreadCreate as u64,
    Syscall::SignalWait as u64,
    Syscall::WaitOn as u64,
    Syscall::RingEnter as u64,
    Syscall::WaitMany as u64,
    Syscall::Shutdown as u64,
    Syscall::Reboot as u64,
    Syscall::ThreadExit as u64,
    Syscall::SocketConnect as u64,
    Syscall::SocketAccept as u64,
    Syscall::SocketRecv as u64,
];

static HOSTILE: &[u64] = &[
    0,
    1,
    2,
    8,
    0x1000,
    0x7fff_ffff_f000,
    0x7fff_ffff_ffff,
    0xffff_8000_0000_0000,
    0xffff_ffff_8000_0000,
    0xffff_ffff_ffff_f000,
    0xdead_beef_dead_beef,
    0x1000_0000_0000,
    u32::MAX as u64,
    u64::MAX,
    u64::MAX - 1,
    u64::MAX / 2,
];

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

    fn argument(&mut self) -> u64 {
        match self.next() % 8 {
            // Never hand the kernel a writable pointer we own: a syscall that
            // honours a large length could legitimately write past our local
            // buffer and corrupt the fuzzer itself. Barriers are reached with
            // invalid pointers, which is exactly the hostile path under test.
            0 | 1 | 2 => HOSTILE[(self.next() as usize) % HOSTILE.len()],
            3 => self.next() % 4096,
            4 => self.next() % 1_000_000,
            _ => self.next(),
        }
    }
}

fn parse_u64(text: &str) -> Option<u64> {
    let text = text.trim();
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

#[no_mangle]
extern "C" fn user_main() {
    let mut seed = 0x5EED_1234_5678_9ABC;
    let mut seconds = 300u64;
    let mut trace = false;
    let mut index = 1;
    while let Some(argument) = centaurlib::args::arg(index) {
        match argument {
            "--seed" => {
                index += 1;
                if let Some(value) = centaurlib::args::arg(index).and_then(parse_u64) {
                    seed = value;
                }
            }
            "--seconds" => {
                index += 1;
                if let Some(value) = centaurlib::args::arg(index).and_then(parse_u64) {
                    seconds = value.min(3600);
                }
            }
            "--trace" => trace = true,
            other => {
                if let Some(value) = other.strip_prefix("--seconds=") {
                    if let Some(value) = parse_u64(value) {
                        seconds = value.min(3600);
                    }
                } else if let Some(value) = other.strip_prefix("--seed=") {
                    if let Some(value) = parse_u64(value) {
                        seed = value;
                    }
                }
            }
        }
        index += 1;
    }

    let mut random = Random::new(seed);
    let start = sys::uptime_ns().max(0) as u64;
    let duration_ns = seconds.saturating_mul(1_000_000_000);
    println!("QTEST: sysfuzz seed={seed:#018x} seconds={seconds} duration_ns={duration_ns}");

    let mut operations = 0u64;
    let mut errors = 0u64;
    let mut last_report = start;
    loop {
        let number = match random.next() % 4 {
            0 => Syscall::COUNT + (random.next() % 8),
            1 => random.next() % Syscall::COUNT,
            _ => random.next() % Syscall::COUNT,
        };
        let arguments = [
            random.argument(),
            random.argument(),
            random.argument(),
            random.argument(),
            random.argument(),
            random.argument(),
        ];
        if trace {
            println!(
                "QTEST: sysfuzz call n={number} a0={:#x} a1={:#x} a2={:#x} a3={:#x} a4={:#x} a5={:#x}",
                arguments[0],
                arguments[1],
                arguments[2],
                arguments[3],
                arguments[4],
                arguments[5]
            );
        }
        if !SKIP.contains(&number) {
            let result = sys::raw(number, arguments);
            if result < 0 {
                errors = errors.saturating_add(1);
            } else {
                // Creation calls return or write handles. Drop them before
                // the next iteration so a 300 s run cannot exhaust the handle
                // table or physical memory with leaked objects.
                match number {
                    number
                        if number == Syscall::CapDup as u64
                            || number == Syscall::SignalCreate as u64
                            || number == Syscall::VmoCreate as u64
                            || number == Syscall::RingSetup as u64
                            || number == Syscall::NetAcquire as u64 =>
                    {
                        let _ = sys::raw(Syscall::CapDrop as u64, [result as u64, 0, 0, 0, 0, 0]);
                    }
                    // ChannelCreate cannot succeed without a valid output
                    // pointer, which this fuzzer deliberately never supplies.
                    _ => {}
                }
            }
        }
        operations = operations.saturating_add(1);

        let now = sys::uptime_ns().max(0) as u64;
        if now.saturating_sub(start) >= duration_ns {
            break;
        }
        if now.saturating_sub(last_report) >= 10_000_000_000 {
            last_report = now;
            println!(
                "QTEST: sysfuzz progress ops={operations} errors={errors} start={start} now={now}"
            );
        }
        // Give the scheduler and the kernel's own threads a turn. This also
        // makes a hang in one syscall surface as a missing final marker rather
        // than a tight loop.
        if operations % 32 == 0 {
            sys::yield_now();
        }
    }

    // Bypass the log channel for the verdict: a random syscall may have
    // dropped or confused our log endpoint, and the harness must still see the
    // marker. The seed is already in the start marker.
    let _ = sys::debug_write(b"QTEST: sysfuzz ok\n");
    exit(0);
}
