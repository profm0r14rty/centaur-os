//! CentaurOS userland runtime: entry point, allocation, capabilities, files,
//! threads, the ring client, and the async executor.
//!
//! Every user program links this crate. It provides [`_start`](crate), which
//! parses `argv`/`envp` from the initial stack, initialises the heap and output
//! routing, and calls the program's `user_main`.
//!
//! The interesting pieces:
//!
//! * [`heap`] — a size-class allocator backed by `vmo_map` pages.
//! * [`fs`] — [`fs::File`] and [`fs::Dir`] over capability handles.
//! * [`ring`] — a safe submission/completion-ring client.
//! * [`rt`] — `block_on`, thread-backed `spawn`, `sleep`, async I/O and
//!   channels, all driven by a ring.

#![no_std]
#![feature(alloc_error_handler)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]

extern crate alloc;

pub mod args;
pub mod error;
pub mod fs;
pub mod heap;
pub mod io;
pub mod net;
pub mod pipe;
pub mod proc;
pub mod ring;
pub mod rt;
pub mod stream;
pub mod sync;
pub mod sys;
pub mod thread;

pub use error::{Error, Result};
pub use io::print_args;

/// Terminate the process with `status`.
pub fn exit(status: i32) -> ! {
    sys::exit(status)
}

/// Yield the CPU to the scheduler.
pub fn yield_now() {
    sys::yield_now()
}

// The user program's entry point, provided by the binary that links this
// crate.
extern "C" {
    fn user_main();
}

core::arch::global_asm!(
    ".global _start",
    ".type _start,@function",
    "_start:",
    // The kernel leaves RSP pointing at argc; hand the original stack pointer to
    // Rust before aligning for the call.
    "mov rdi, rsp",
    "xor rbp, rbp",
    "and rsp, -16",
    "call {start}",
    "ud2",
    start = sym start_rust,
);

/// The Rust entry point. `stack_pointer` points at `argc`.
extern "C" fn start_rust(stack_pointer: u64) -> ! {
    // SAFETY: the kernel laid out argc/argv/envp/auxv at `stack_pointer` before
    // entering ring 3, and the stack lives for the whole process.
    unsafe { args::init(stack_pointer) };
    io::init();
    // Refuse to run against a kernel built from a different ABI. Without this
    // check a mismatch shows up as a wrong syscall number or a jump to a null
    // handler rather than a diagnostic.
    let kernel_abi = sys::abi_version();
    if kernel_abi != i64::from(centaur_abi::ABI_VERSION) {
        if kernel_abi < 0 {
            println!(
                "fatal: ABI mismatch: kernel does not report an ABI version (errno {}); userland expects {}",
                -kernel_abi,
                centaur_abi::ABI_VERSION
            );
        } else {
            println!(
                "fatal: ABI mismatch: kernel {} userland {}; rebuild userland against this kernel",
                kernel_abi,
                centaur_abi::ABI_VERSION
            );
        }
        exit(126);
    }
    // SAFETY: the binary that links this crate defines `user_main`.
    unsafe { user_main() };
    exit(0)
}

/// The panic handler: print the message and exit non-zero.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write as _;
    let _ = writeln!(&mut io::Stderr, "panic: {}", info);
    exit(1)
}

/// The allocation-failure handler.
#[alloc_error_handler]
fn allocation_failed(layout: core::alloc::Layout) -> ! {
    crate::println!(
        "out of memory: {} bytes aligned to {}",
        layout.size(),
        layout.align()
    );
    exit(2)
}
