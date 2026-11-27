//! CentaurOS PID 1: print a banner and exit cleanly.

#![no_std]
#![no_main]

use centaurlib::println;

/// The userland entry point, called by `centaurlib`'s `_start`.
#[no_mangle]
extern "C" fn user_main() {
    println!("hello from userland");
}
