//! `cfs-bench`: measure the cost of one commit at 1k/10k/100k files.
//!
//! Setup uses transaction groups so building the population is not the thing
//! being measured. The measured operation is a single `create` (which is its
//! own group and therefore commits), and the reported write count is the
//! number of 4 KiB block writes the device saw during that commit.

use std::env;
use std::process::exit;
use std::time::Instant;

use centaur_fs::mem::MemDevice;
use centaur_fs::{FileSystem, FileType, BLOCK_SIZE, ROOT_INO};

const SECTOR: usize = 512;
const GROUP: usize = 1_000;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let size_mb = args
        .iter()
        .position(|arg| arg == "--size-mb")
        .and_then(|index| args.get(index + 1))
        .and_then(|value| value.parse().ok())
        .unwrap_or(256u64);
    let checkpoints: Vec<usize> = match args
        .iter()
        .position(|arg| arg == "--files")
        .and_then(|index| args.get(index + 1))
    {
        Some(value) => value
            .split(',')
            .filter_map(|item| item.parse().ok())
            .collect(),
        None => vec![1_000, 10_000, 100_000],
    };
    if checkpoints.is_empty() {
        eprintln!("cfs-bench: --files needs a comma-separated list");
        exit(2);
    }

    let bytes = vec![0u8; (size_mb as usize).saturating_mul(1024 * 1024)];
    let device = MemDevice::from_bytes(bytes, SECTOR);
    let mut filesystem = FileSystem::format(device.clone()).unwrap_or_else(|error| {
        eprintln!("cfs-bench: format: {error}");
        exit(1);
    });

    println!(
        "cfs-bench: image={} MiB block={} B, groups of {GROUP}",
        size_mb, BLOCK_SIZE
    );
    println!(
        "{:>10}  {:>12}  {:>10}  {:>8}  {:>10}",
        "files", "commit_us", "blocks", "depth", "free_blocks"
    );

    let mut created = 0usize;
    for checkpoint in checkpoints {
        if checkpoint <= created {
            continue;
        }
        while created < checkpoint {
            let batch = (checkpoint - created).min(GROUP);
            filesystem.begin();
            for _ in 0..batch {
                let name = format!("f{created}");
                let _ = filesystem.create(ROOT_INO, &name, FileType::File);
                created += 1;
            }
            filesystem.fsync().unwrap_or_else(|error| {
                eprintln!("cfs-bench: setup group: {error}");
                exit(1);
            });
        }
        device.reset_writes();
        let started = Instant::now();
        let name = format!("measure{checkpoint}");
        filesystem
            .create(ROOT_INO, &name, FileType::File)
            .unwrap_or_else(|error| {
                eprintln!("cfs-bench: measured create: {error}");
                exit(1);
            });
        let elapsed = started.elapsed();
        let blocks = device.write_count();
        let depth = filesystem.tree_height().unwrap_or(0);
        println!(
            "{:>10}  {:>12}  {:>10}  {:>8}  {:>10}",
            checkpoint,
            elapsed.as_micros(),
            blocks,
            depth,
            filesystem.free_blocks()
        );
        filesystem.unlink(ROOT_INO, &name).unwrap_or_else(|error| {
            eprintln!("cfs-bench: measured unlink: {error}");
            exit(1);
        });
    }
}
