//! CentaurOS PID 1.
//!
//! Product images compile the boot-configuration path; test images compile the
//! legacy self-test driver. The two paths share no runtime switch, so no test
//! marker or test module can leak into a product binary.

#![no_std]
#![no_main]

extern crate alloc;

#[cfg(feature = "selftest")]
mod selftest;

#[cfg(not(feature = "selftest"))]
mod product;

/// The userland entry point, called by `centaurlib`'s `_start`.
#[no_mangle]
extern "C" fn user_main() {
    #[cfg(feature = "selftest")]
    selftest::run();
    #[cfg(not(feature = "selftest"))]
    product::run();
}
