//! `cfs-space-cycle`: run create/write/delete/snapshot/delete cycles and write
//! the final image so `cfsck` can audit it.
//!
//! This is the host reproduction of the R3.3 free-space test: the in-memory
//! assertion lives in `centaur-fs`, and this tool produces a real image for the
//! independent cfsck reachability audit.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::exit;

use centaur_fs::mem::MemDevice;
use centaur_fs::{FileSystem, FileType, ROOT_INO};

const SECTOR: usize = 512;

fn main() {
    let mut path = PathBuf::from("target/cfs-cycles.img");
    let mut cycles = 10_000u32;
    let mut size_mb = 32u64;
    let args: Vec<String> = env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--path" => {
                index += 1;
                path = PathBuf::from(args.get(index).unwrap_or_else(|| usage()));
            }
            "--cycles" => {
                index += 1;
                cycles = args
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_else(|| usage());
            }
            "--size-mb" => {
                index += 1;
                size_mb = args
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_else(|| usage());
            }
            "-h" | "--help" => usage(),
            other => {
                eprintln!("unknown argument: {other}");
                usage();
            }
        }
        index += 1;
    }

    let bytes = vec![0u8; (size_mb as usize).saturating_mul(1024 * 1024)];
    let device = MemDevice::from_bytes(bytes, SECTOR);
    let mut filesystem = FileSystem::format(device.clone()).unwrap_or_else(|error| {
        eprintln!("cfs-space-cycle: format: {error}");
        exit(1);
    });
    let baseline = filesystem.free_blocks();
    for cycle in 0..cycles {
        let name = format!("cycle{cycle}");
        let file = filesystem
            .create(ROOT_INO, &name, FileType::File)
            .unwrap_or_else(|error| {
                eprintln!("cfs-space-cycle: create {cycle}: {error}");
                exit(1);
            });
        filesystem
            .write(file, 0, &[0xCD; 8192])
            .unwrap_or_else(|error| {
                eprintln!("cfs-space-cycle: write {cycle}: {error}");
                exit(1);
            });
        filesystem.unlink(ROOT_INO, &name).unwrap_or_else(|error| {
            eprintln!("cfs-space-cycle: unlink {cycle}: {error}");
            exit(1);
        });
        filesystem
            .snapshot_create("transient")
            .unwrap_or_else(|error| {
                eprintln!("cfs-space-cycle: snapshot {cycle}: {error}");
                exit(1);
            });
        filesystem
            .snapshot_delete("transient")
            .unwrap_or_else(|error| {
                eprintln!("cfs-space-cycle: drop snapshot {cycle}: {error}");
                exit(1);
            });
        let free = filesystem.free_blocks();
        if free != baseline {
            eprintln!("cfs-space-cycle: cycle {cycle}: free {free} != baseline {baseline}");
            exit(1);
        }
    }
    let audit = filesystem.audit().unwrap_or_else(|error| {
        eprintln!("cfs-space-cycle: audit: {error}");
        exit(1);
    });
    filesystem.fsync().unwrap_or_else(|error| {
        eprintln!("cfs-space-cycle: fsync: {error}");
        exit(1);
    });
    fs::write(&path, device.image()).unwrap_or_else(|error| {
        eprintln!("write {}: {error}", path.display());
        exit(1);
    });
    println!(
        "cfs-space-cycle: {} cycles, baseline={} free={} leaked={} reachable-free={} orphan={} accounting={}",
        cycles,
        baseline,
        filesystem.free_blocks(),
        audit.leaked.len(),
        audit.reachable_but_free.len(),
        audit.orphan_extents,
        if audit.accounting_ok { "ok" } else { "BAD" }
    );
    if !audit.leaked.is_empty()
        || !audit.reachable_but_free.is_empty()
        || audit.orphan_extents != 0
        || !audit.accounting_ok
    {
        eprintln!("cfs-space-cycle: audit is NOT clean");
        exit(1);
    }
    println!("cfs-space-cycle: image {}", path.display());
}

fn usage() -> ! {
    eprintln!("usage: cfs-space-cycle [--path IMAGE] [--cycles N] [--size-mb N]");
    exit(2);
}
