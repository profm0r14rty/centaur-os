# CentaurFS (CFS)

CentaurFS is CentaurOS's copy-on-write filesystem: 4 KiB blocks, a CoW B+tree,
Merkle CRC32C checksums, extents, retained-root snapshots, and a kernel
write-back page cache. It is deliberately smaller than ext4, Btrfs, or ZFS.

```text
 physical block
 0        +----------------------+  superblock slot A (generation N)
 1        +----------------------+  superblock slot B (generation N-1)
 2..N     +----------------------+
          |  4 KiB CFS blocks    |  B+tree nodes, file data, free tree
          +----------------------+
```

## On-disk format

Each superblock slot records the generation, block count, root pointer, free
tree pointer, inode cursor, free-block count, and up to 24 snapshot descriptors.
Every slot has a CRC32C over the whole 4 KiB. Mount chooses the valid slot with
the highest generation; two invalid slots are `EIO`, never a guess.

The tree key is `(inode, kind, offset)`, where `kind` is one of `Inode`, `Data`,
`Dir`, or `Free`:

| Kind | Offset | Value |
| --- | --- | --- |
| `Inode` | 0 | mode, type, size, link count |
| `Data` | logical block | physical run + per-block CRC32C |
| `Dir` | name hash | bucket of `(name, child inode, child kind)` |
| `Free` | physical block | free run length |

Directory hash collisions are resolved by scanning the bucket. There is no
separate inode table, journal, or fixed bitmap.

## Merkle checksums

Every internal pointer stores the CRC32C of the entire child block. The root
CRC is in the superblock, and file-data extents carry a CRC per data block.
Reading a block verifies the pointer before interpreting it. `scrub` walks the
current tree, every snapshot tree, and the free tree, and returns `EIO` plus a
log line on the first mismatch.

```text
superblock -> root block (crc in superblock)
                 |
                 +-> internal block (crc in parent pointer)
                         |
                         +-> leaf block (crc in parent pointer)
                                 |
                                 +-> data extent blocks (crc per block in value)
```

## Commit protocol

A transaction builds a fresh main tree and free tree in free blocks, then:

1. writes every new tree block (parent pointers contain child CRCs);
2. flushes the device;
3. writes the alternate superblock slot with a new generation;
4. flushes again.

Only step 3 makes the transaction visible. A crash before it leaves the old
slot authoritative; a crash after it leaves the new slot authoritative. The
old root and old free tree are kept alive until the new superblock is durable,
then reclaimed by a later mark-and-sweep pass.

The current writer rebuilds the tree from a sorted in-memory map on each
commit. That is still a B+tree on disk, but it trades CPU for a small,
auditable split/merge implementation. It is appropriate for the Phase 7 image
sizes and is a known future optimisation.

## Snapshots and reclamation

A snapshot descriptor retains the current root, free root, inode cursor, and
free count. `snapshot_create` is a superblock operation: no data block is
copied. `snapshot_list` reads the descriptor table. Rollback restores the
retained roots, commits a new generation, and runs mark-and-sweep.

There is no persistent per-block refcount table. Blocks unreachable from the
current root and every snapshot root are rebuilt into the free tree on demand
(delete, rollback, scrub, or low space). Until that pass completes, unreachable
blocks are leaked, never reused incorrectly. This keeps the on-disk format
small; it is the main trade-off compared with Btrfs.

## Kernel integration

`root=virtio` or `root=nvme` selects a block device from the kernel command
line. If the mount succeeds, PID 1 is loaded from `/bin/init` on CentaurFS;
otherwise the kernel falls back to the cpio initramfs. The second Limine entry
passes `snapshot=base`, so a rollback can be selected at boot.

File reads and writes go through a small LRU write-back page cache in the
kernel: dirty 4 KiB pages are kept in memory, a kernel writeback thread flushes
them every second, `fsync`/snapshot operations flush synchronously, and shutdown
flushes before powering off.

Snapshot system calls are capability-gated: the caller must present the root
file handle with `READ` (list) or `READ|WRITE` (create/rollback/delete).

## Tools

- `mkfs-centaurfs` formats and populates a host image (used by `xtask mkdisk`).
- `cfsck` mounts an image, scrubs every tree, and prints free/snapshot state.
- `xtask mkdisk` builds a populated 16 MiB image with `/bin/init`,
  `/etc/hello.txt`, and `/etc/persist.txt`.

## Host tests and fuzzing

- In-memory block device with per-write crash injection.
- Crash test aborts after every write of a file update and remounts; the file
  is always either the old or the new contents, never a mix.
- Proptest model test against an independent in-memory reference filesystem.
- ENOSPC test on a tiny device, checking the previous file survives.
- Snapshot create/write/rollback/delete with a remount.
- Scrub corruption test (flipped block must return `EIO`, not panic).
- `cargo fuzz run cfs_mount` feeds arbitrary bytes to mount and scrub.

## Honest comparison

| Feature | CentaurFS | ext4 | Btrfs | ZFS |
| --- | --- | --- | --- | --- |
| Metadata journal/replay | No (CoW superblock) | Yes (journal) | No (CoW) | No (CoW + ZIL) |
| Data checksums | Per block (extent CRC) | No (metadata only) | Yes (data + metadata) | Yes (data + metadata) |
| Snapshots | Yes, retained root | No (LVM needed) | Yes | Yes |
| Writable clones | Yes (rollback + CoW) | No | Yes | Yes |
| Send/receive | No | No | Yes | Yes |
| Compression | No | Optional | Yes | Yes |
| Deduplication | No | No | Optional | Yes |
| Encryption | No | Optional (fscrypt) | No (dm-crypt) | Yes |
| Multi-device/RAID | No | No | Yes | Yes |
| Online resize | No | Yes | Yes | Yes |
| Hard links | No (yet) | Yes | Yes | Yes |
| Extended attributes/ACLs | No | Yes | Yes | Yes |
| Crash consistency testing | Every-write injection | Journal replay | CoW | CoW + ZIL |
| Maturity | Experimental, Phase 7 | Production | Production | Production |

CentaurFS does **not** claim ext4/Btrfs/ZFS feature parity. It offers a small,
reviewable CoW core with verifiable metadata, cheap snapshots, and an honest
test story. The missing features are non-goals for Phase 7, not accidental
omissions.
