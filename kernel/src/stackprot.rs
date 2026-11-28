//! Stack-smashing protection.
//!
//! The kernel is built with `-Z stack-protector=strong`. On this freestanding
//! target rustc emits calls to `__stack_chk_guard` and `__stack_chk_fail`
//! instead of the usual thread-local `%fs:0x28` canary, so the kernel supplies
//! both symbols here.
//!
//! The guard is a per-boot random value. It is seeded as early as possible from
//! the TSC (before the CSPRNG exists) and reseeded from the CSPRNG once that is
//! available. Changing the guard after early boot is safe because no function
//! whose canary was created with the old value can still be on the stack: the
//! reseed happens in `kmain_after_switch` after the early boot functions have
//! returned.

use crate::cpu;

/// The canary compared by every protected function's epilogue.
///
/// `#[no_mangle]` is required: the compiler emits a reference to this exact
/// symbol. It is written only during boot, before any thread other than the
/// boot thread exists, and read concurrently afterwards.
#[no_mangle]
pub static mut __stack_chk_guard: usize = 0;

/// Called by a protected function when its canary changed.
///
/// Reaching this means a kernel stack buffer overflow (or an intentional
/// corruption in a negative test). There is no recovery: report and stop.
#[no_mangle]
pub extern "C" fn __stack_chk_fail() -> ! {
    panic!("stack smashing detected: __stack_chk_guard canary mismatch");
}

/// Seed the canary from the TSC before the CSPRNG is available.
pub fn init_early() {
    let tsc = cpu::rdtsc();
    let mixed = tsc.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(17) ^ 0xA5A5_5A5A_C3C3_3C3C;
    set_guard((mixed | 1) as usize);
}

/// Reseed the canary from the ChaCha20 CSPRNG.
pub fn reseed() {
    let value = crate::rand::next_u64();
    set_guard((value | 1) as usize);
}

/// The current canary (test-only accessor).
pub fn guard() -> usize {
    // SAFETY: the guard is a plain `usize` written only during boot and read
    // here on the boot CPU; there is no outstanding mutable reference.
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(__stack_chk_guard)) }
}

/// Whether the canary was seeded. It must be nonzero: a zero canary makes a
/// zeroed stack buffer look intact.
pub fn self_test() -> bool {
    guard() != 0 && guard() & 1 == 1
}

fn set_guard(value: usize) {
    // SAFETY: called during boot on the boot CPU before other CPUs or threads
    // exist. No reference to the static is live across this write.
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!(__stack_chk_guard), value);
    }
}
