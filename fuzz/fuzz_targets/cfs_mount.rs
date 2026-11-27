#![no_main]

//! Feed arbitrary bytes to the CentaurFS mount and scrub paths.
//!
//! The target must never panic. A malformed image is expected to return an
//! error; a valid image must scrub cleanly.

use libfuzzer_sys::fuzz_target;

use centaur_fs::mem::MemDevice;
use centaur_fs::FileSystem;

fuzz_target!(|data: &[u8]| {
    if data.len() < 1024 {
        return;
    }
    // Keep individual fuzz cases bounded; mount reads a handful of blocks.
    let limit = data.len().min(1024 * 1024);
    let device = MemDevice::from_bytes(data[..limit].to_vec(), 512);
    if let Ok(mut filesystem) = FileSystem::mount(device) {
        let _ = filesystem.scrub();
        let _ = filesystem.snapshot_list();
        let _ = filesystem.stat(centaur_fs::ROOT_INO);
    }
});
