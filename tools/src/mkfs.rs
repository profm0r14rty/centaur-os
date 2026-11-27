//! `mkfs-centaurfs`: create a populated CentaurFS image on the host.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::exit;

use centaur_fs::mem::MemDevice;
use centaur_fs::{FileSystem, FileType, ROOT_INO};

const SECTOR: usize = 512;

fn main() {
    let mut path = PathBuf::from("centaur-root.img");
    let mut size_mb = 16u64;
    let mut init: Option<PathBuf> = None;
    let args: Vec<String> = env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--path" => {
                index += 1;
                path = PathBuf::from(args.get(index).unwrap_or_else(|| usage()));
            }
            "--size-mb" => {
                index += 1;
                size_mb = args
                    .get(index)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_else(|| usage());
            }
            "--init" => {
                index += 1;
                init = Some(PathBuf::from(args.get(index).unwrap_or_else(|| usage())));
            }
            "-h" | "--help" => usage(),
            other => {
                eprintln!("unknown argument: {other}");
                usage();
            }
        }
        index += 1;
    }

    let init = init.unwrap_or_else(|| PathBuf::from("target/x86_64-centaur-user/release/init"));
    let init_bytes = fs::read(&init).unwrap_or_else(|error| {
        eprintln!("read {}: {error}", init.display());
        exit(1);
    });

    let bytes = vec![0u8; (size_mb as usize).saturating_mul(1024 * 1024)];
    let device = MemDevice::from_bytes(bytes, SECTOR);
    let mut filesystem = FileSystem::format(device.clone()).unwrap_or_else(|error| {
        eprintln!("format: {error}");
        exit(1);
    });

    let bin = filesystem
        .create(ROOT_INO, "bin", FileType::Directory)
        .expect("mkdir bin");
    let init_ino = filesystem
        .create(bin, "init", FileType::File)
        .expect("create init");
    filesystem
        .write(init_ino, 0, &init_bytes)
        .expect("write init");

    let etc = filesystem
        .create(ROOT_INO, "etc", FileType::Directory)
        .expect("mkdir etc");
    let hello = filesystem
        .create(etc, "hello.txt", FileType::File)
        .expect("create hello");
    filesystem
        .write(hello, 0, b"hello from disk\n")
        .expect("write hello");
    let persist = filesystem
        .create(etc, "persist.txt", FileType::File)
        .expect("create persist");
    filesystem
        .write(persist, 0, b"original\n")
        .expect("write persist");

    filesystem.fsync().expect("fsync");
    fs::write(&path, device.image()).unwrap_or_else(|error| {
        eprintln!("write {}: {error}", path.display());
        exit(1);
    });
    println!(
        "mkfs-centaurfs: {} ({} MiB, init {} bytes, persist inode {})",
        path.display(),
        size_mb,
        init_bytes.len(),
        persist
    );
}

fn usage() -> ! {
    eprintln!("usage: mkfs-centaurfs [--path IMAGE] [--size-mb N] [--init ELF]");
    exit(2);
}
