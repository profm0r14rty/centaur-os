//! `cfsck`: mount, scrub, and audit a CentaurFS image on the host.
//!
//! Exit status is 0 only when every checksum verifies and the reachability
//! audit finds no leaked blocks, no reachable-but-free blocks, no orphan
//! extents, and matching free-space accounting.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::exit;

use centaur_fs::mem::MemDevice;
use centaur_fs::{FileSystem, ROOT_INO};

const SECTOR: usize = 512;

fn main() {
    let mut path = PathBuf::from("centaur-root.img");
    let mut repair = false;
    let args: Vec<String> = env::args().skip(1).collect();
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => usage(),
            "--repair" => repair = true,
            other if other.starts_with('-') => {
                eprintln!("unknown argument: {other}");
                usage();
            }
            other => path = PathBuf::from(other),
        }
        index += 1;
    }

    let bytes = fs::read(&path).unwrap_or_else(|error| {
        eprintln!("read {}: {error}", path.display());
        exit(1);
    });
    if bytes.len() % SECTOR != 0 {
        eprintln!("cfsck: image size is not a multiple of {SECTOR}");
        exit(1);
    }
    let version = if bytes.len() >= 12 && &bytes[0..8] == centaur_fs::MAGIC {
        Some(u32::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11],
        ]))
    } else {
        None
    };
    if version == Some(1) {
        eprintln!(
            "cfsck: CentaurFS v1 image; offline migration to v2 is required (this build refuses v1)"
        );
        exit(1);
    }
    let device = MemDevice::from_bytes(bytes, SECTOR);
    let mut filesystem = FileSystem::mount(device.clone()).unwrap_or_else(|error| {
        eprintln!("cfsck: mount failed: {error}");
        exit(1);
    });
    if repair {
        filesystem.recover().unwrap_or_else(|error| {
            eprintln!("cfsck: repair failed: {error}");
            exit(1);
        });
        println!("cfsck: repaired free-space map from retained roots");
    }
    let report = filesystem.scrub().unwrap_or_else(|error| {
        eprintln!("cfsck: scrub failed: {error}");
        exit(1);
    });
    let root = filesystem.stat(ROOT_INO).unwrap_or_else(|error| {
        eprintln!("cfsck: root inode: {error}");
        exit(1);
    });
    let audit = filesystem.audit().unwrap_or_else(|error| {
        eprintln!("cfsck: audit failed: {error}");
        exit(1);
    });
    println!(
        "cfsck: generation={} root-mode={:#o} data-blocks={} free-tree-blocks={} snapshot-blocks={}",
        filesystem.generation(),
        root.mode,
        report.data_blocks,
        report.free_blocks,
        report.snapshot_blocks
    );
    println!(
        "cfsck: reachable={} free={} pending={} leaked={} reachable-free={} orphan-extents={} accounting={}",
        audit.reachable_blocks,
        audit.free_blocks,
        audit.pending_blocks,
        audit.leaked.len(),
        audit.reachable_but_free.len(),
        audit.orphan_extents,
        if audit.accounting_ok { "ok" } else { "BAD" }
    );
    for (start, end) in &audit.leaked {
        println!("cfsck: LEAK blocks {start}..{end}");
    }
    for (start, end) in &audit.reachable_but_free {
        println!("cfsck: REACHABLE-BUT-FREE blocks {start}..{end}");
    }
    let snapshots = filesystem.snapshot_list();
    if snapshots.is_empty() {
        println!("cfsck: no snapshots");
    } else {
        for snapshot in snapshots {
            println!(
                "cfsck: snapshot id={} name={} generation={}",
                snapshot.id, snapshot.name, snapshot.generation
            );
        }
    }
    if repair {
        fs::write(&path, device.image()).unwrap_or_else(|error| {
            eprintln!("cfsck: write repaired image: {error}");
            exit(1);
        });
    }
    if !audit.leaked.is_empty()
        || !audit.reachable_but_free.is_empty()
        || audit.orphan_extents != 0
        || !audit.accounting_ok
    {
        eprintln!("cfsck: image is NOT clean");
        exit(1);
    }
    println!("cfsck: clean");
}

fn usage() -> ! {
    eprintln!("usage: cfsck [--repair] [IMAGE]");
    exit(2);
}
