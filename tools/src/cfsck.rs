//! `cfsck`: mount and scrub a CentaurFS image on the host.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::exit;

use centaur_fs::mem::MemDevice;
use centaur_fs::{FileSystem, ROOT_INO};

const SECTOR: usize = 512;

fn main() {
    let mut path = PathBuf::from("centaur-root.img");
    let args: Vec<String> = env::args().skip(1).collect();
    if let Some(value) = args.first() {
        match value.as_str() {
            "-h" | "--help" => usage(),
            other if other.starts_with('-') => {
                eprintln!("unknown argument: {other}");
                usage();
            }
            other => path = PathBuf::from(other),
        }
    }

    let bytes = fs::read(&path).unwrap_or_else(|error| {
        eprintln!("read {}: {error}", path.display());
        exit(1);
    });
    if bytes.len() % SECTOR != 0 {
        eprintln!("cfsck: image size is not a multiple of {SECTOR}");
        exit(1);
    }
    let device = MemDevice::from_bytes(bytes, SECTOR);
    let mut filesystem = FileSystem::mount(device).unwrap_or_else(|error| {
        eprintln!("cfsck: mount failed: {error}");
        exit(1);
    });
    let report = filesystem.scrub().unwrap_or_else(|error| {
        eprintln!("cfsck: scrub failed: {error}");
        exit(1);
    });
    let root = filesystem.stat(ROOT_INO).unwrap_or_else(|error| {
        eprintln!("cfsck: root inode: {error}");
        exit(1);
    });
    println!(
        "cfsck: clean generation={} root-mode={:#o} data-blocks={} free-tree-blocks={} snapshot-blocks={} free={}",
        filesystem.generation(),
        root.mode,
        report.data_blocks,
        report.free_blocks,
        report.snapshot_blocks,
        filesystem.free_blocks(),
    );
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
}

fn usage() -> ! {
    eprintln!("usage: cfsck [IMAGE]");
    exit(2);
}
