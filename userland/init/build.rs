//! Build script for the `init` user binary.
//!
//! Emits the shared userland linker script so `init` is linked at the fixed
//! user load base with permission-split program headers.

use std::env;
use std::path::PathBuf;

fn main() {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let linker_script = manifest_dir.join("../linker.ld");
    println!("cargo:rerun-if-changed={}", linker_script.display());
    println!("cargo:rustc-link-arg=-T{}", linker_script.display());
    println!("cargo:rustc-link-arg=--gc-sections");
}
