//! Product PID 1.
//!
//! P0.2 replaces this stub with the boot.toml-driven service manager and
//! interactive shell. Keeping the product path separate now guarantees that no
//! self-test code is linked into a product image.

use centaurlib::{println, sys};

/// Run the product boot path.
pub fn run() -> ! {
    println!("CentaurOS product image");
    println!("product boot configuration lands in the next micro-goal");
    loop {
        sys::sleep_ns(1_000_000_000);
    }
}
