# CentaurFS v2 design

Status: **implemented** (Phase R3). Supersedes the v1 rebuild-on-commit writer
described in `docs/design/centaurfs.md`.

This document is the design of the second-generation CentaurFS (CFS) writer.
It keeps the v1 on-disk philosophy (4 KiB blocks, two superblock slots, a
copy-on-write B+tree, Merkle child checksums, retained-root snapshots) and
replaces the three parts that did not scale:

1. every commit rebuilt both B+trees from sorted in-memory maps;
2. there was one implicit transaction per operation;
3. free space was rebuilt by mark-and-sweep and leaked blocks between sweeps.

The new on-disk version is **2**. Version 1 images are refused, not migrated
in place.

## 1. Goals and non-goals

### Goals

- A commit that changes one key touches **O(log n)** tree nodes, not the whole
  tree. Splits, merges, and rebalances are part of the normal path.
- Transaction groups: many namespace/data operations can share one commit.
  `fsync` is an explicit fast path that either flushes an empty group or
  commits the pending group and then flushes the device.
- Free space is tracked by **extent records with birth and death
  generations**. A block is reused only when no retained snapshot and no
  registered reader can reach it. Normal operation never runs a
  mark-and-sweep pass and never loses the free-space accounting.
- Crash consistency: a mount sees the old committed root or the new committed
  root. No journal replay.
- Corruption is `EIO`/`Corrupt`, never a panic.
- Existing host tests (crash injection, proptest model, mount fuzz) continue
  to pass unchanged.
- cfsck can prove reachability, report leaked and orphan extents, and detect a
  free extent that is still reachable.

### Non-goals

- Multi-writer transactions inside the core. The core is still `&mut self`;
  the kernel serialises it with a sleeping filesystem mutex. Lock design is in
  §7.
- Compression, encryption, dedup, RAID, quotas, online resize.
- A general-purpose allocator capable of defragmentation.

## 2. On-disk format

```text
 block 0   superblock slot A
 block 1   superblock slot B
 block 2.. data, main-tree nodes, free-tree nodes
```

The v1 layout is unchanged at the top level. v2 changes the node header and
the value encodings below.

### 2.1 Superblock (v2)

```rust
struct Superblock {
    magic: [u8; 8],       // "CENTAUFS"
    version: u32,         // 2
    block_size: u32,      // 4096
    generation: u64,      // txg of this commit
    block_count: u64,
    root: BlockPtr,       // main tree
    free_root: BlockPtr,  // free-space tree
    next_ino: u64,
    free_blocks: u64,     // FREE + PENDING blocks (not owned by a live tree)
    snapshots: SnapshotDesc[<=24],
    checksum: u32,        // CRC32C with this word zero
}
```

`SnapshotDesc` keeps `root`, `free_root`, `next_ino`, and `free_blocks` for
rollback, exactly as v1. A snapshot is a retained state, not a copy.

### 2.2 Node header (v2)

```text
 offset size field
 0      4    magic "CFSN"
 4      2    level (0 = leaf)
 6      2    entry count
 8      8    birth generation (txg that wrote this block)
 16     8    reserved, zero
 24     ..   entries
```

The `birth` generation is what makes generation-based reclamation possible:
when the block is replaced, the writer knows when it was born without keeping
a separate allocation-generation map.

Leaf entry: `key(24) value_len(2) value`.
Internal entry: `key(24) child_block(8) child_crc32c(4)`.

Internal keys are lower bounds: they equal the first key of the child at the
time the parent was written. Search takes the last entry with
`entry.key <= target`. Splits, merges, and removes repair the lower bound for
the affected child as they walk back up, so the invariant is restored after
every mutation.

### 2.3 Keys and values

The key remains `(inode, kind, offset)` with kinds `Inode`, `Data`, `Dir`,
`Free`. Values changed in two places:

**Data extent** (was `physical:u64, len:u32, crc[4]`):

```text
 physical:u64 | len:u32 | birth:u64 | crc32c[len]:u32
```

**Free-space extent**:

```text
 len:u64 | birth:u64 | death:u64 | state:u8
 state 0 = FREE     (death = 0, immediately allocatable)
 state 1 = PENDING  (death > 0, not allocatable yet)
```

Allocated blocks are simply absent from the free tree. The free tree only
contains reusable and pending-dead extents. A block's birth is stored in the
block that describes it: a tree node header or a data extent value.

## 3. Incremental copy-on-write B+tree

### 3.1 In-memory working tree

The committed tree is represented on disk. The writer keeps a lazy,
node-granular working copy:

- a node is loaded only when a path reaches it;
- a loaded node is immutable until a mutation calls `ensure_private`;
- `ensure_private` marks the node dirty, remembers the old physical block and
  its birth, and drops the on-disk pointer. It **does not copy the node** and
  does not touch its children. This is the path-copying step: the old block is
  still intact for crash fallback and for snapshots, but the in-memory node is
  now private to the transaction.
- the children referenced by that node are unchanged ids; only the nodes on
  the mutated path become dirty.

The physical copy happens at commit, bottom-up:

1. every dirty node is written to a newly allocated block;
2. internal entries are rewritten with their children's new block and CRC;
3. the old block of each dirty node is handed to the space tracker with the
   current transaction generation as its death generation;
4. the new root pointer is published in the superblock last.

A one-key change dirties exactly the root-to-leaf path, so it writes
`depth + 1` main-tree blocks. With 4 KiB nodes holding tens to hundreds of
entries, depth is 1 for small trees and 3–4 for 100k files. The benchmark in
`tools/src/fsbench.rs` measures this for 1k/10k/100k files.

### 3.2 Split

A leaf splits when its serialized bytes exceed one block. The split point is
the first entry at or after half the used bytes, with at least one entry on
each side. An internal node splits at `entries.len() / 2`. The right half
becomes a new sibling; the parent inserts a `(first_key_of_right, right)`
branch entry. If the parent overflows, the split propagates in the same
transaction. The root split creates a new root one level higher. No block is
ever modified in place.

### 3.3 Merge and rebalance

After a removal, a non-root node underflows when its serialized entries use
less than one quarter of a block. The parent then:

1. tries the right sibling: if the combined used bytes fit in one block, the
   two nodes are merged and the parent entry is removed; otherwise one entry
   is moved from the sibling to the child and the sibling's lower bound is
   updated;
2. otherwise tries the left sibling in the mirror way;
3. if the node has no sibling, nothing happens; the root is collapsed
   separately.

The sibling is made private before it is changed, so a merge never modifies a
block that a snapshot or the old committed root can see. A discarded node's
old block is added to the pending-free set at commit.

The root collapse rule is: an internal root with one child is replaced by that
child; an empty leaf root makes the tree empty. This is the only case where
the tree height shrinks.

### 3.4 Bounds

- Leaf capacity: `BLOCK_SIZE - 24` bytes.
- Internal capacity: `(BLOCK_SIZE - 24) / 36` entries.
- Underflow threshold: `BLOCK_SIZE / 4` used bytes.
- Maximum depth: 64 in the reader/checker; the writer's recursion is bounded
  by the same constant.

## 4. Transaction groups and fsync

### 4.1 Group lifecycle

- Without `begin`, each public operation is a group of one: apply, commit,
  flush.
- `begin()` opens an explicit group. Operations mutate an in-memory view and
  record an undo log. No block is written until the group commits.
- `commit()` / `fsync()` closes the group: apply every touched key to the
  working tree, commit the tree(s), write the superblock, then flush the
  device. `fsync()` on an empty group is a single `device.flush()`.
- An operation that fails inside a group restores only its own changes from
  the undo log. The group remains open.
- A commit failure (for example ENOSPC) aborts the group and reloads the last
  committed roots from the superblock. The caller sees the error; the
  filesystem is at the previous committed state.

The undo log is a list of `(key, old_value)` in modification order. Restoring
in reverse order is correct even if an operation changed the same key twice.
The touched-key set is the union of the keys the successful operations
changed. Commit applies only those keys to the B+tree, so a group of `k`
operations still costs `O(k log n)` node updates and no full-tree rebuild.

### 4.2 Why not write per operation

The v1 writer rebuilt the tree per operation. That made every commit O(n) in
blocks written and made a batched workload (package install, unpack, fsstress)
quadratic. The v2 group writer amortises the superblock write and device flush
over all operations in the group, which is also what makes fsync a meaningful
barrier.

## 5. Free-space management with birth/death generations

### 5.1 Space record

The free tree is the authoritative space map. Its entries are extents:

```rust
struct SpaceExtent {
    len: u64,
    birth: u64,   // txg that allocated the extent (0 for original free space)
    death: u64,   // txg that freed it (0 while still FREE)
    state: Free | Pending,
}
```

A FREE extent has `death == 0` and may be allocated. A PENDING extent has
`death > 0` and must not be allocated until it is promoted.

### 5.2 Reuse rule

A retained state (snapshot or registered reader) at generation `S` can see a
block iff `birth <= S < death` (with `death = 0` meaning still alive). A
PENDING extent is promoted to FREE when, for every retained generation `S`:

```text
S < birth  OR  S >= death
```

Equivalently:

- `birth > max(retained generations)`: every retained state is older than the
  block, so none can reference it; or
- `death <= min(retained generations)`: every retained state was taken at or
  after the block died, so none can reference it.

Both the oldest and newest retained generation are therefore consulted, not
just one. "Retained generations" includes every snapshot descriptor, every
in-flight reader registered with the filesystem (the kernel registers a
generation for a reader that holds a retained root; the host core has no
readers, so its set is empty), and the other superblock slot (the crash
fallback, which may reference blocks for one more generation). This is the
ZFS/Btrfs dead-list idea without a persistent refcount tree.

### 5.3 Normal commit

When a node or data extent is replaced at transaction `G`:

1. its old block, old birth, and `death = G` are appended to the pending-free
   set;
2. new blocks are taken from FREE extents; they are absent from the free tree
   and their birth is `G` in the new node header or data extent value;
3. after the space deltas are applied, old PENDING extents that satisfy §5.2
   are promoted, and adjacent FREE extents are coalesced;
4. only the free-tree leaves on the dirty paths are rewritten.

There is no full mark-and-sweep. The free tree is not rebuilt, so it cannot be
"lost" or duplicated. A crash before the new superblock leaves the old
superblock and old free tree authoritative; blocks written for the uncommitted
transaction are unreachable and are reported by cfsck as leaked, not silently
reused.

### 5.4 Snapshots

- Create: copy the current root/free root/next inode/free count into a
  descriptor and commit the superblock. O(1) tree blocks.
- Delete: remove the descriptor and commit. Promotion now sees one fewer
  retained generation, so blocks that only the deleted snapshot could reach
  become FREE in the same commit (or the next one, if they were freed after
  the snapshot generation).
- Rollback: install the snapshot's roots, then **rebuild the space map from
  reachability of the restored root and all remaining snapshot roots**. This is
  the one exceptional mark pass; it exists because a rollback deliberately
  discards a state whose allocations would otherwise be orphans. It runs only
  on rollback, never on the normal allocation path.

### 5.5 cfsck

`cfsck` walks every reachable tree from the current root and every snapshot
root, verifies every Merkle checksum and leaf key order, and compares the
reachable block set with the free tree:

- **reachable but FREE** → `EIO` (the allocator could hand out a live block);
- **neither reachable nor listed FREE/PENDING** → leaked blocks;
- **a data extent that overlaps a FREE extent** → orphan/overlapping extent;
- **free count mismatch** → accounting corruption.

`cfsck` exits non-zero and prints the offending ranges. It never repairs
silently; repair is a separate, explicit operation.

## 6. Crash consistency

Commit order:

1. allocate and write new data blocks (immediately, on write);
2. write new main-tree nodes, children before parents;
3. write new free-tree nodes, children before parents;
4. `device.flush()`;
5. write the alternate superblock slot with the new generation, roots, and
   free count;
6. `device.flush()`.

A crash before step 5 leaves the previous superblock valid. A crash during
step 5 is detected by the slot CRC and the other slot is used. The host crash
injector aborts after every Nth write and remounts; it accepts only the old or
new state. v1 had this property too; v2 preserves it while writing far fewer
blocks.

The free tree is updated in the same transaction as the main tree. A crash
after some new tree blocks were written but before the superblock means those
blocks are not in either tree; cfsck reports them as leaked. They are never
mistaken for free.

## 7. Concurrency model (kernel)

The core is single-writer. The kernel provides concurrency around it with
these locks, in this order:

1. **Per-inode sleeping lock** (`Mutex` from `kernel::sync`, keyed by inode).
   Serialises two operations on the same inode (write vs truncate vs unlink).
   Different inodes proceed independently.
2. **Page-cache shard spinlock** (N shards, keyed by `(ino, page)`). Protects
   only the shard's `BTreeMap` and LRU list. It is held for map lookup,
   insertion, removal, and the `dirty` bit update. It is **never** held across
   `read_blocks`/`write_blocks`/`flush`.
3. **Filesystem mutex** (sleeping). Serialises the `&mut` core: metadata
   changes, commit, and device I/O. The block-device trait is synchronous, so
   the thread sleeps inside this mutex while the device completes; no
   spinlock is held. Lock order is inode → filesystem.

Lock order is documented and checked by the existing lockdep build
(`kernel --features lockdep`). No path takes the filesystem mutex and then a
page-shard spinlock; writeback snapshots dirty pages under the shard lock,
releases it, then takes the filesystem mutex.

### 7.1 Page cache

The cache is sharded (8 shards). Each shard has its own spinlock and LRU. A
page is `(data, dirty, in_flight)`. Read path:

1. shard lock: look up; if present, copy out and touch; release;
2. on miss: filesystem mutex: read the file range; release;
3. shard lock: insert; release.

Write path:

1. shard lock: look up/insert, copy bytes in, set dirty; release;
2. the page is written back by the writeback thread or on fsync/eviction.

### 7.2 Writeback and throttling

A kernel thread wakes every second and when dirty pages cross a high-water
mark. It snapshots a bounded batch of dirty pages under the shard lock, drops
the lock, writes them through the filesystem mutex, and marks them clean. If
the batch is larger than the throttle budget it sleeps between batches so a
single writer cannot monopolise the block device. fsync/close/shutdown flush
all shards before the final `device.flush()`.

### 7.3 Readahead

Each open file keeps a sequential-read detector (`last_page`, `run`). On the
second consecutive page read, the kernel issues an asynchronous readahead of
up to 8 pages through the filesystem mutex. Readahead is best-effort: a
failure clears the window and never fails the user read.

### 7.4 Flush barriers

- virtio-blk: a `VIRTIO_BLK_T_FLUSH` request is submitted on queue 0 and the
  driver waits for used-ring completion before returning from `flush()`.
- NVMe: an NVM Flush command is submitted and its completion is polled before
  `flush()` returns.
- Shutdown/power-off: `cfs::flush()` runs before the power syscall and before
  the shutdown exit path; the kernel logs a warning if it fails.

## 8. Format version and migration

`VERSION = 2`.

Mount reads both superblock slots. For each valid-looking slot it checks the
version field **before** interpreting any v1 structure:

| version | action |
| --- | --- |
| 2 | mount |
| 1 | refuse with `Unsupported`; print "CentaurFS v1 image; offline migration required" |
| other | refuse with `Unsupported` |

There is no in-place v1→v2 conversion in this phase. A v1 image has no `birth`
field in node headers and no generation records in the free tree, so writing
v2 structures into it would require rebuilding both trees and the space map.
That is an offline tool (a future `cfsck --upgrade`), not a mount-time guess.
The refusal rule is deliberately strict: mounting a v1 image read-write with a
v2 writer could reuse a block that a v1 snapshot still references.

`mkfs-centaurfs` and `xtask mkdisk` always format v2.

## 9. Testing

- Existing v1 tests are kept: create/write/read/unlink, directories/rename,
  sparse writes, snapshots, corruption detection, crash injection after every
  Nth write, ENOSPC, proptest model, and `cargo fuzz run cfs_mount`.
- New `commit_is_sublinear`: measure blocks written for one change after 1k,
  10k, and 100k files; the count must grow no faster than the tree depth.
- New `space_returns_to_baseline`: 10,000 cycles of create → write → delete →
  snapshot → delete snapshot, asserting `free_blocks()` returns to the exact
  baseline and `scrub()` stays clean.
- New `audit`/cfsck: reachability, leak, orphan, and free-count checks.
- Crash injection is re-run for the new commit path; the accepted states are
  still only old or new.

## 10. Measured commit cost

`tools/src/fsbench.rs` creates files through transaction groups, then times a
single create + fsync and counts device writes. The expected shape is:

| files | blocks written for one change |
| --- | --- |
| 1k | depth + free-tree path (~8–12) |
| 10k | same order |
| 100k | one extra level at most |

The exact table is appended to `progress.md` with the machine and build
profile, because the absolute times are host-dependent. The invariant is the
block count, not the microsecond number.
