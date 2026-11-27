//! Build script for the Chiron kernel.
//!
//! Emits the linker-script path and `--gc-sections` to the link step so the
//! kernel is linked at its fixed higher-half address and dead sections are
//! dropped.

use std::env;
use std::path::PathBuf;

fn main() {
    // Emit the linker script as an absolute path so the link step works no
    // matter which directory cargo is invoked from.
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let linker_script = manifest_dir.join("linker.ld");
    println!("cargo:rerun-if-changed={}", linker_script.display());
    println!("cargo:rustc-link-arg=-T{}", linker_script.display());
    println!("cargo:rustc-link-arg=--gc-sections");
}
