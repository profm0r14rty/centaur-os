//! Build script for the Chiron kernel.
//!
//! Emits the linker-script path, PIE link flags, and `--gc-sections` to the
//! link step. The kernel is a static position-independent executable so Limine
//! can apply a KASLR slide before transferring control.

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
    // Static PIE: no interpreter and no lazy binding; every relocation is a
    // link-time RELATIVE entry that Limine applies along with the KASLR slide.
    println!("cargo:rustc-link-arg=-pie");
    println!("cargo:rustc-link-arg=--no-dynamic-linker");
    // Read-only data contains relocated absolute pointers (vtables and jump
    // tables). They are written by the bootloader before the final mapping, so
    // the link must permit text relocations even though the image never writes
    // them at runtime.
    println!("cargo:rustc-link-arg=-z");
    println!("cargo:rustc-link-arg=notext");
}
