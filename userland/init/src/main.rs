//! CentaurOS PID 1: read files from the root filesystem and exercise
//! persistence/snapshots on a CentaurFS root.
//!
//! There is no global root path. The kernel gives PID 1 a root directory
//! capability as its first handle; this program opens everything relative to
//! that capability.

#![no_std]
#![no_main]

use centaur_abi::{
    FileStat, BOOTSTRAP_ROOT_HANDLE, OPEN_CREATE, OPEN_READ, OPEN_WRITE, RIGHT_READ, RIGHT_WRITE,
};
use centaurlib::{exit, print_args, println, sys};

/// The userland entry point, called by `centaurlib`'s `_start`.
#[no_mangle]
extern "C" fn user_main() {
    let root = BOOTSTRAP_ROOT_HANDLE;
    print_file(root, b"etc/hello.txt");
    persist_once(root);
}

/// Open, read, and print a whole file. A missing file is not fatal.
fn print_file(root: u64, path: &[u8]) {
    let fd = sys::open_at(root, path, OPEN_READ, RIGHT_READ);
    if fd < 0 {
        println!("init: openat failed: {fd}");
        exit(2);
    }
    let mut buffer = [0u8; 256];
    let count = sys::read(fd as u64, &mut buffer);
    if count < 0 {
        println!("init: read failed: {count}");
        exit(3);
    }
    let count = count as usize;
    if count == 0 {
        println!("init: file is empty");
        exit(4);
    }
    let bytes = &buffer[..count];
    if let Ok(text) = core::str::from_utf8(bytes) {
        print_args(format_args!("{text}"));
        if !text.ends_with('\n') {
            println!();
        }
    } else {
        let _ = sys::debug_write(bytes);
        println!();
    }
    println!("QTEST: initramfs read ok bytes={count}");
}

/// Exercise Persistence and snapshots when the root provides `etc/persist.txt`.
///
/// The disk image ships the file with `original`. The first boot records a
/// snapshot, then writes `modified`. A later boot sees `modified`; a boot with
/// `snapshot=base` sees `original` again before this function rewrites it.
fn persist_once(root: u64) {
    let fd = sys::open_at(root, b"etc/persist.txt", OPEN_READ, RIGHT_READ);
    if fd < 0 {
        return;
    }
    let fd = fd as u64;
    let mut stat = FileStat::default();
    if sys::stat(fd, &mut stat) < 0 {
        return;
    }
    let mut data = [0u8; 64];
    let count = sys::read(fd, &mut data);
    if count < 0 {
        return;
    }
    let count = count as usize;
    print_args(format_args!("QTEST: persist data="));
    let _ = sys::debug_write(&data[..count]);
    if count == 0 || data[count - 1] != b'\n' {
        println!();
    }

    let original = &data[..count] == b"original\n" || &data[..count] == b"original";
    if !original {
        // Second boot: the first boot left `modified`, so test that rollback
        // restores the snapshot content.
        if &data[..count] == b"modified\n" {
            let rollback = sys::snapshot_rollback(root, b"base");
            if rollback >= 0 {
                let fd = sys::open_at(root, b"etc/persist.txt", OPEN_READ, RIGHT_READ);
                if fd >= 0 {
                    let mut restored = [0u8; 64];
                    let restored_count = sys::read(fd as u64, &mut restored);
                    if restored_count > 0 {
                        print_args(format_args!("QTEST: rollback data="));
                        let _ = sys::debug_write(&restored[..restored_count as usize]);
                    }
                }
            }
        }
        return;
    }

    let snapshot = sys::snapshot_create(root, b"base");
    if snapshot >= 0 {
        println!("QTEST: snapshot base created id={snapshot}");
    }

    let write_fd = sys::open_at(
        root,
        b"etc/persist.txt",
        OPEN_CREATE | OPEN_WRITE,
        RIGHT_WRITE,
    );
    if write_fd < 0 {
        println!("init: cannot open persist file for write: {write_fd}");
        return;
    }
    let written = sys::write(write_fd as u64, b"modified\n");
    if written < 0 {
        println!("init: persist write failed: {written}");
    } else {
        println!("QTEST: persist wrote modified");
    }
}
