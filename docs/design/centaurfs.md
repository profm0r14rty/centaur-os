# CentaurFS (CFS) design

Status: **superseded** by [`centaurfs-v2.md`](./centaurfs-v2.md) in Phase R3.
This document describes the v1 writer and is kept for history.

CentaurFS is a copy-on-write filesystem for CentaurOS. It targets a single
writer, 4 KiB blocks, crash consistency, cheap snapshots, and verifiable
metadata. It is deliberately smaller than ext4/Btrfs/ZFS.

## 1. Goals and non-goals

### Goals

- 4 KiB filesystem blocks on any `BlockDevice` (512-byte sector devices are
  adapted by the driver-facing layer).
- Crash consistency with no journal replay: a mount sees either the previous
  committed state or the new committed state.
- Copy-on-write B+tree with keys `(inode, kind, offset)`.
- Extents for file data.
- Per-block CRC32C stored in the parent pointer, forming a Merkle tree from the
  superblock down to every leaf.
- Copy-on-write free-space tracking.
- O(1) snapshots that retain a root, writable clones, list, rollback, delete.
- Scrub that reports `EIO` and a log line, never a panic.
- Host tests: in-memory block device, crash injection after every Nth write,
  proptest model against a reference filesystem, and a cargo-fuzz mount target.
- ENOSPC handled before any metadata is committed.

### Non-goals (for 7.2/7.3)

- Multi-writer transactions or concurrency beyond one filesystem lock.
- Compression, encryption, deduplication, checksums of file *data* semantics
  beyond block integrity (data blocks are checksummed by the same parent
  pointer, but CFS does not scrub file contents against a separate hash).
- RAID, quotas, ACLs, extended attributes, journalled quotas, online resize.
- Symlinks and hard links across directories.
- POSIX `fsync` of a single file independent of the global commit. `fsync`
  commits the whole pending transaction; there is one writer.

## 2. On-disk layout

```text
 physical block
 0        +----------------------+  superblock slot A
 1        +----------------------+  superblock slot B
 2..N     +----------------------+  data / B+tree blocks (allocated by free tree)
          |  CFS block (4 KiB)   |
          +----------------------+
```

There is no fixed inode table, no fixed journal, and no fixed bitmap. Every
metadata structure is a block reachable from a superblock slot.

### 2.1 Superblock

Each 4 KiB slot contains:

```rust
struct Superblock {
    magic: [u8; 8],              // "CENTAUFS"
    version: u32,
    block_size: u32,             // 4096
    generation: u64,             // monotonically increasing commit number
    block_count: u64,
    root: BlockPtr,              // current tree root
    free_root: BlockPtr,         // current free-space tree root
    next_ino: u64,
    free_blocks: u64,            // accounted free blocks
    snapshots: SnapshotTable,    // fixed-capacity descriptor array
    checksum: u32,               // CRC32C over the slot with this field zero
}
```

`BlockPtr` is `{ block: u64, crc32c: u32 }`.

Two slots alternate. A commit writes the slot whose generation is older (or
whose content is invalid), increments `generation`, flushes, then writes the
superblock last. Mount reads both slots, validates magic/version/checksum and
basic ranges, and chooses the valid slot with the highest generation. If both
are invalid, mount returns `EIO`; it never guesses.

The fixed snapshot table is part of the superblock so snapshot create/delete
is one superblock write (O(1) in data blocks). Capacity is bounded (for
example 32 descriptors); exhaustion returns `ENOSPC`/`ENOTSUP` rather than
silently dropping a snapshot.

```rust
struct SnapshotDesc {
    id: u64,
    name: [u8; 32],              // UTF-8, NUL padded
    generation: u64,
    root: BlockPtr,
    free_root: BlockPtr,
    next_ino: u64,
    free_blocks: u64,
}
```

A descriptor captures enough state to roll back: inode space and the free tree
must match the retained tree, otherwise rollback could allocate over live
snapshot blocks.

### 2.2 B+tree keys

Every tree entry uses the same key:

```rust
#[repr(C)]
struct Key {
    inode: u64,
    kind: u8,     // Inode, Data, Dir, Free
    offset: u64,
}
```

Keys sort by `(inode, kind, offset)` in little-endian numeric order. The tree
is a B+tree: internal nodes only route, leaves hold values, and leaves are
chained for range scans. `kind` partitions one inode's inode record, data
extents, and directory entries without extra trees.

| Kind | `offset` | Value |
| --- | --- | --- |
| `Inode` | 0 | inode record (mode, type, size, link count) |
| `Data` | logical block number | extent `(physical_block, block_count)` |
| `Dir` | 64-bit name hash | `(name_len, name bytes, child_ino, child_kind)` |
| `Free` | physical block number | free extent length in blocks |

Directory hash collisions are allowed: leaves may contain several entries with
the same key and are scanned in order; the full name breaks ties. This keeps
lookup simple and avoids a second index.

The free-space tree is a separate tree with `inode = 0`; the inode allocator
never returns 0. Its root is in the superblock and follows the same CoW and
checksum rules as the main tree.

### 2.3 Node format

```text
+--------------------------------------------------------------+
| magic (4) | level (u16) | entries (u16) | reserved/flags      |
+--------------------------------------------------------------+
| entry 0: key | value_len | value | child_ptr (internal only)   |
| ...                                                          |
+--------------------------------------------------------------+
| free space / padding to 4096                                 |
+--------------------------------------------------------------+
```

- Leaf entries store inline values: inode records, extents, directory entries,
  and free extents are all small (directory names are limited to 255 bytes).
- Internal entries store a key, a child block number, and the **CRC32C of the
  entire child block**. The root pointer in the superblock does the same.
- A node never exceeds one 4 KiB block. A split propagates upward as part of
  the same CoW path.
- The child CRC is checked before a child is trusted. A mismatch is `EIO`; the
  block is not interpreted, indexed, or freed.

This is a Merkle tree: corrupting any block makes the pointer that references
it fail, and that failure propagates to the root without needing a full-image
scan on every read.

## 3. Copy-on-write transactions

### 3.1 Read path

`get(key)` starts at the superblock root, verifies each child CRC, descends by
key, and returns the leaf value. Reads never take a write lock beyond the
filesystem's single outer lock. A bad checksum returns `EIO`.

### 3.2 Write path

A write transaction:

1. Takes the filesystem writer lock.
2. Builds a reservation of blocks needed for the worst case: path copies,
   splits, extent updates, free-tree updates, and the superblock. If the free
   tree cannot satisfy it, return `ENOSPC` **before** modifying anything.
3. Applies mutations to an in-memory transaction overlay. Each changed node is
   serialized into a *new* block. Old nodes are never modified in place.
4. Copies every ancestor of every changed leaf up to a new root. Each new
   pointer stores the CRC of its new child.
5. Updates the free tree: blocks that became unreachable from every live root
   are inserted; newly allocated blocks are removed. With snapshots present,
   old blocks that might still be reachable are not freed eagerly (see §5.4).
6. `flush()` the device.
7. Writes the new superblock into the alternate slot, with a new generation
   and new root/free-root pointers, then flushes again.

Only step 7 makes the transaction visible. A crash before it leaves the old
superblock authoritative; a crash after it leaves the new root authoritative.
If the new superblock is torn, its checksum fails and mount falls back to the
old slot.

### 3.3 Crash injection contract

The host harness aborts after every Nth `write_blocks`/`flush` call. For every
N and every operation, the remount must produce either:

- the state before the operation, or
- the state after the operation,

and never a third state. The test checks inode contents, directory listings,
free-space accounting, and snapshot table validity.

## 4. Files and extents

A file's data is a set of extents keyed by logical block number. Writes split
and merge adjacent physical runs:

```text
 key (ino=7, Data, 0)  -> (phys=100, len=4)   logical blocks 0..3
 key (ino=7, Data, 4)  -> (phys=200, len=2)   logical blocks 4..5
```

Reading maps a logical range through the extents. A hole reads as zeroes. A
write that overwrites part of an extent copies the affected blocks (CoW) and
rewrites the extent map; a write that appends allocates new blocks.

`truncate` removes extents beyond the new length and truncates a partial
boundary extent logically; it does not need to zero the discarded blocks.

The inode record tracks mode, type, size, link count, and owner (uid/gid are
stored but not enforced until a later phase).

## 5. Snapshots, clones, rollback, delete

### 5.1 Create (O(1) data)

`snapshot_create(name)`:

1. Finds a free descriptor slot in the superblock.
2. Copies the current `root`, `free_root`, `next_ino`, and `free_blocks` into
   the descriptor, plus the name and generation.
3. Commits the superblock.

No tree block is copied. Cost is one superblock write. Existing blocks become
shared between the current root and the snapshot root.

### 5.2 List

`snapshot_list` reads the superblock's descriptor array. No tree walk.

### 5.3 Rollback and writable clones

`snapshot_rollback(name)`:

1. Verifies the descriptor and its root CRC.
2. Replaces the current root, free root, inode cursor, and free count with the
   descriptor's values.
3. Commits a new generation.
4. Runs a mark-and-sweep reclaim pass (or defers it until space is needed) to
   account for blocks allocated after the snapshot; those blocks are not in
   the snapshot's free tree.

After rollback the filesystem is writable; writes are ordinary CoW writes from
the restored root. That is the writable-clone behaviour: clone = rollback to a
snapshot and continue.

The snapshot descriptor remains valid after rollback so the same point can be
restored again. Deleting it is explicit.

### 5.4 Delete and reclamation

Deleting a snapshot removes its descriptor and commits. Blocks that were only
reachable from that descriptor are now unreachable. Because CFS does not keep a
per-block reference count in 7.3, reclamation is a **mark-and-sweep** pass:

1. Mark every block reachable from the current root and from every remaining
   snapshot root, verifying child CRCs while walking.
2. Rebuild the free tree from all allocated blocks not marked.
3. Commit the new free tree and superblock.

The pass is bounded by the number of allocated blocks and runs on delete, on
rollback, on scrub, and when the allocator cannot satisfy a reservation.
Correctness does not depend on running it eagerly: unreachable blocks are
leaked, not reused, until the pass completes. This avoids the much larger
persistent refcount structure while still reclaiming correctly.

If profiling later shows GC pauses are too large, a persistent refcount tree
can replace mark-and-sweep without changing the on-disk key format.

## 6. Integrity

### 6.1 Per-block CRC32C

Every block's CRC32C is stored in its parent pointer. The root's CRC is in the
superblock. There is no per-block trailing checksum that could be confused with
file data; the Merkle parent is the authority.

### 6.2 Scrub

`scrub()` walks from the current root and every snapshot root:

- verifies the root CRC against the superblock;
- verifies every child pointer's CRC before descending;
- checks node magic, level, entry count, key ordering, and value bounds;
- detects cycles by refusing to descend below level 0 and by tracking visited
  block numbers in the host harness (the kernel uses a bounded depth);
- on failure logs `target: "cfs"` with the block number and expected/actual
  CRC, and returns `EIO`.

Scrub never panics on malformed metadata. It does not repair in 7.3; repair is
a future tool (`cfsck` grows it in 7.4).

### 6.3 Mount validation

Mount validates both superblock slots before choosing one. It rejects:

- bad magic/version/checksum;
- `block_size != 4096`;
- roots outside the device;
- snapshot descriptors with out-of-range roots or unterminated names;
- duplicate snapshot names.

A valid older slot is preferred over an invalid newer slot. Two valid slots are
ordered by generation.

## 7. Space accounting and ENOSPC

The superblock records `free_blocks`; the free tree is the authoritative map.
Every allocation removes a run and decrements the count; every free inserts a
run and increments it. The count is checked against the free tree during mount
and scrub.

A transaction reserves worst-case metadata before touching any block. If the
reservation cannot be met, it returns `ENOSPC` with the old tree unchanged.
Tests use a tiny in-memory device to force ENOSPC during create, write, split,
snapshot, and GC, and assert that the filesystem still mounts and the previous
contents are intact.

## 8. Host-testable API

`crates/centaur-fs` is `no_std` + `alloc`, generic over
`centaur_block::BlockDevice`, and has a `std` feature for host tools. The core
API is:

```rust
pub struct FileSystem<D: BlockDevice> { /* ... */ }

impl<D: BlockDevice> FileSystem<D> {
    pub fn format(device: D) -> Result<Self, FsError>;
    pub fn mount(device: D) -> Result<Self, FsError>;
    pub fn create(&mut self, parent: Inode, name: &str, kind: FileType) -> Result<Inode, FsError>;
    pub fn read(&mut self, inode: Inode, offset: u64, buf: &mut [u8]) -> Result<usize, FsError>;
    pub fn write(&mut self, inode: Inode, offset: u64, data: &[u8]) -> Result<usize, FsError>;
    pub fn truncate(&mut self, inode: Inode, size: u64) -> Result<(), FsError>;
    pub fn unlink(&mut self, parent: Inode, name: &str) -> Result<(), FsError>;
    pub fn mkdir(&mut self, parent: Inode, name: &str) -> Result<Inode, FsError>;
    pub fn readdir(&mut self, inode: Inode, cursor: u64) -> Result<Option<DirEntry>, FsError>;
    pub fn rename(&mut self, parent: Inode, from: &str, to_parent: Inode, to: &str) -> Result<(), FsError>;
    pub fn commit(&mut self) -> Result<(), FsError>; // fsync
    pub fn snapshot_create(&mut self, name: &str) -> Result<u64, FsError>;
    pub fn snapshot_list(&self) -> Result<Vec<SnapshotInfo>, FsError>;
    pub fn snapshot_rollback(&mut self, name: &str) -> Result<(), FsError>;
    pub fn snapshot_delete(&mut self, name: &str) -> Result<(), FsError>;
    pub fn scrub(&mut self) -> Result<ScrubReport, FsError>;
}
```

The exact types may change during implementation, but the layering constraint
does not: pure logic and the on-disk format live in `centaur-fs`; the kernel
only supplies a `BlockDevice`, a buffer/cache, and syscall glue.

## 9. Test plan

### 9.1 In-memory block device

A host-only device records every write, can be told to fail or abort after a
given write index, and reopens from the same byte vector. It reports 512-byte
sectors while CFS uses 4 KiB blocks, exercising the adapter.

### 9.2 Crash injection

For each mutating operation and each N in `0..=writes_in_operation`:

1. Format/mount a fresh image.
2. Apply a known sequence of operations up to a checkpoint.
3. Abort the device after the Nth write of the target operation.
4. Mount a fresh filesystem over the same bytes.
5. Assert the tree is either the old or the new state (never mixed), both
   superblocks validate or one is selected deterministically, and scrub passes.

### 9.3 Proptest model

A reference filesystem is a `BTreeMap<Inode, Node>` with `BTreeMap<String,
Inode>` directories and `Vec<u8>` files. Random sequences of create, mkdir,
write, truncate, unlink, rename, snapshot, rollback, and delete are applied to
both; directory listings, file contents, inode sizes, free-block accounting,
and snapshot names must match. The model is kept deliberately independent of
the B+tree implementation.

### 9.4 Fuzz

`fuzz/fuzz_targets/cfs_mount.rs` feeds arbitrary bytes to `mount` and `scrub`.
It must not panic, must not loop forever, and must return an error for
malformed images. The gate runs `cargo fuzz run cfs_mount -- -max_total_time=60`.

### 9.5 ENOSPC

Use a device just large enough for a format and one small file, then force
create/write/snapshot/GC to run out. Every failure must be `ENOSPC`, no partial
file or snapshot may appear, and a subsequent successful operation must work.

## 10. Milestone split

- **MG 7.2:** format, mount, B+tree, extents, files/directories, commit,
  crash injection, model proptest, fuzz mount.
- **MG 7.3:** snapshot descriptors, list/rollback/delete, mark-and-sweep
  reclamation, space accounting/ENOSPC tests, scrub and integrity tests.

MG 7.4 only wires the finished core into the kernel and tools; it does not
change the on-disk format without a version bump and a new ADR.

## 11. Implementation notes (MG 7.2/7.3)

The implementation keeps the format above and makes these concrete choices:

- The writer rebuilds the main and free trees from sorted maps on each commit.
  The on-disk nodes are real B+tree leaves and internal nodes with Merkle
  child pointers, but there is no incremental split/merge path yet.
- File-data extents are capped at 32 blocks so their per-block CRC array fits
  in one leaf value. Writes rewrite the affected file's extent set.
- The old current root and old free tree are marked live while a new
  superblock is being written, so a crash cannot overwrite the fallback state.
  A later mark-and-sweep pass reclaims them.
- `snapshot_create/list/delete` are superblock operations. Rollback restores
  the snapshot roots and runs reclamation.
- The kernel page cache is a 64-page LRU. Dirty pages flush every second from a
  kernel thread, on snapshot operations, and on shutdown.
- `xtask mkdisk` and `mkfs-centaurfs` build the populated image used by the
  two-boot qtest.
