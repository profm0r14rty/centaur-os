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

    // xtask injects `<git-short-hash> <date>`; a plain `cargo build` falls
    // back to a visibly non-release identifier.
    println!("cargo:rerun-if-env-changed=CENTAUR_BUILD_ID");
    let build_id = env::var("CENTAUR_BUILD_ID").unwrap_or_else(|_| String::from("dev"));
    println!("cargo:rustc-env=CENTAUR_BUILD_ID={build_id}");
}
