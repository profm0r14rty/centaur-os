# CentaurFS (CFS)

CentaurFS is CentaurOS's copy-on-write filesystem: 4 KiB blocks, an
incremental CoW B+tree, Merkle CRC32C checksums, extents, retained-root
snapshots, generation-based free-space reclamation, and a sharded kernel
write-back page cache. It is deliberately smaller than ext4, Btrfs, or ZFS.

The full design is in
[`docs/design/centaurfs-v2.md`](../design/centaurfs-v2.md) and
[ADR-0032](../adr/0032-centaurfs-v2-incremental.md).

```text
 physical block
 0        +----------------------+  superblock slot A (generation N)
 1        +----------------------+  superblock slot B (generation N-1)
 2..N     +----------------------+
          |  4 KiB CFS blocks    |  B+tree nodes, file data, free tree
          +----------------------+
```

## On-disk format (version 2)

Each superblock slot records the format version (2), generation, block count,
main-tree root, free-tree root, inode cursor, free-block count, and up to 24
snapshot descriptors. Every slot has a CRC32C over the whole 4 KiB. Mount
chooses the valid slot with the highest generation. A version 1 image is
**refused** with `Unsupported`; it has no birth/death generations and must be
migrated offline.

The tree key is `(inode, kind, offset)`, where `kind` is one of `Inode`, `Data`,
`Dir`, or `Free`:

| Kind | Offset | Value |
| --- | --- | --- |
| `Inode` | 0 | mode, type, size, link count |
| `Data` | logical block | physical run, birth generation, per-block CRC32C |
| `Dir` | name hash | bucket of `(name, child inode, child kind)` |
| `Free` | physical block | length, birth, death, FREE/PENDING state |

Every node header carries the transaction generation that wrote it. A data
extent carries its allocation generation. That is enough to decide when a
freed block may be reused without a per-block refcount tree.

Directory hash collisions are resolved by scanning the bucket. There is no
separate inode table, journal, or fixed bitmap.

## Incremental commit

A mutation makes the nodes on the root-to-leaf path private, splits on
overflow, and merges/rebalances on underflow. A commit writes only those dirty
nodes, children before parents, then the new superblock:

1. write new data blocks when a file is written;
2. write dirty main-tree nodes, bottom-up;
3. write dirty free-tree nodes, bottom-up;
4. flush the device;
5. write the alternate superblock slot with the new generation;
6. flush again.

Only step 5 makes the transaction visible. A crash before it leaves the old
slot authoritative; a crash during it is caught by the slot CRC and the other
slot is used. A one-key change touches `O(log n)` nodes. `cfs-bench` measures
one commit after 1k/10k/100k files; the block count stays in the low tens.

## Merkle checksums

Every internal pointer stores the CRC32C of the entire child block. The root
CRC is in the superblock, and file-data extents carry a CRC per data block.
Reading a block verifies the pointer before interpreting it. `scrub` walks the
current tree, every snapshot tree, and the free tree, and returns `EIO` on the
first mismatch. `cfsck` adds a reachability audit: a block that is reachable
but listed FREE, a leaked block, or an extent overlapping FREE space fails the
check.

## Transaction groups

Without `begin`, every operation is a group of one and commits immediately.
`begin()` opens a group; operations accumulate an undo log and a touched-key
set. `commit()`/`fsync()` applies only those keys, pays one superblock write,
and flushes once. `fsync()` on an empty group is a single device flush. A
failed operation restores its own undo entries; a failed commit reloads the
last committed roots.

## Free space and snapshots

A freed extent is recorded with its birth generation and a death generation of
the transaction that freed it. It is **PENDING** and is not allocated until no
retained state can reach it:

```text
birth <= S < death   for every snapshot/reader generation S
```

When that is false for every retained generation (including the other
superblock slot, which is the crash fallback) the extent becomes **FREE**.
Adjacent FREE extents are coalesced. This is the ZFS/Btrfs dead-list idea
without a persistent refcount tree, and normal allocation never runs a
mark-and-sweep pass.

A snapshot descriptor retains the current root, free root, inode cursor, and
free count. `snapshot_create` is a superblock operation: no data block is
copied. Deleting a snapshot removes one retained generation; the commit then
promotes extents that only that snapshot could reach. Rollback installs the
retained roots and rebuilds the space map from every remaining retained root;
that is the one exceptional reachability pass, because rollback deliberately
discards allocations that would otherwise be orphans.

`cfsck --repair` performs the same reachability rebuild for an image that
crashed in the middle of a commit. It keeps blocks referenced by the fallback
superblock PENDING, so repair cannot hand out a block that a crash fallback
still needs.

## Kernel integration

The kernel keeps one `&mut` filesystem core behind a sleeping filesystem
mutex. Per-inode sleeping locks serialise compound inode operations. The page
cache is split into four shards; each shard's spinlock protects only its map
and LRU and is never held across block I/O. A throttled writeback thread
flushes dirty pages in bounded bursts, sequential reads trigger an eight-page
readahead, and shutdown/snapshot paths flush the page cache before the final
device flush. virtio-blk and NVMe flush commands wait for completion, so the
superblock is ordered after its tree blocks.

## Tools and tests

- `mkfs-centaurfs` formats v2. `mkdisk --full` builds the CFS-root userland
  image.
- `cfsck [--repair] IMAGE` scrubs and audits; `--repair` rebuilds free space.
- `cfs-bench` prints the one-commit time and block count at 1k/10k/100k files.
- `cfs-space-cycle` runs 10k create/write/delete/snapshot/delete cycles and
  writes an image for cfsck.
- Host tests keep the crash injector (abort after every Nth write), the
  proptest model, and the `cfs_mount` fuzz target, plus the 10k-cycle baseline
  test and a sublinear-commit check.
