# ADR-0032: CentaurFS v2 — incremental COW B+tree, transaction groups, and generation-based reclamation

- Status: accepted
- Date: 2026-11-30
- Phase: R3
- Supersedes: the writer and free-space parts of ADR-0015 (the on-disk
  philosophy and Merkle checksum decision remain)

## Context

ADR-0015 chose a copy-on-write B+tree with retained-root snapshots and
mark-and-sweep reclamation. The v1 implementation kept its promise of crash
consistency and simple snapshots, but its writer rebuilt both B+trees from
sorted maps on every operation. That has three consequences measured in
Phase R2/R3:

1. A one-key change writes every leaf and internal node. Cost is O(n) blocks,
   not O(log n). Creating 100k files is quadratic in blocks written.
2. There is no transaction group. Every `create`/`write` pays a full tree
   rebuild plus a superblock write plus a flush, so a batch workload (package
   unpack, fsstress, a shell script doing many small writes) is dominated by
   metadata I/O.
3. Free space is rebuilt by mark-and-sweep on delete/rollback/low-space. With
   snapshots present, a block freed by an ordinary overwrite is leaked until
   a sweep runs, and the sweep itself rewrites the whole free tree.

Phase R3 raises the load: 1k/10k/100k-file commits must be sublinear, 10k
create/write/delete/snapshot/delete cycles must return the free count to the
baseline exactly, cfsck must prove there are no leaked or orphan extents, and
the kernel must run the same core with per-inode locks and a sharded page
cache. Mark-and-sweep and whole-tree rebuilds cannot meet those goals.

## Decision

CentaurFS v2 uses:

1. **Incremental path-copying COW B+tree.** A mutation makes the nodes on the
   root-to-leaf path private, splits on overflow, merges/rebalances on
   underflow, and writes only dirty nodes at commit. `ensure_private` keeps
   the node's old physical block and birth generation; the physical copy
   happens bottom-up at commit. A one-key change touches O(log n) nodes.
2. **Transaction groups.** `begin()` opens a group; operations accumulate an
   undo log and a touched-key set; `commit()`/`fsync()` applies only those keys
   and performs one superblock write and one flush. `fsync()` with an empty
   group is a single device flush. A failed operation rolls back its own undo
   entries; a failed commit reloads the last committed roots.
3. **Birth/death generations per extent.** The free tree stores FREE and
   PENDING extents with `birth` and `death` transaction generations. A PENDING
   extent is promoted only when no retained snapshot or registered reader can
   reach it (`S < birth || S >= death` for every retained generation S).
   Normal allocation never runs mark-and-sweep and the free tree is updated
   incrementally rather than rebuilt. Rollback is the only operation that
   reconstructs the space map from reachability, because it deliberately
   discards allocations that would otherwise be orphans.
4. **On-disk version 2.** Node headers gain a `birth` generation. Data-extent
   values gain a birth generation. Free-tree values become
   `(len, birth, death, state)`. The superblock version is 2. Version 1 images
   are refused at mount with `Unsupported` and must go through an offline
   migration; they are never interpreted as v2 because v1 has no birth/death
   data and a v2 writer could otherwise reuse a block retained by a v1
   snapshot.
5. **Kernel concurrency.** A per-inode sleeping lock protects compound inode
   operations; the page cache is sharded with short-lived spinlocks that are
   never held across block I/O; a single sleeping filesystem mutex serialises
   the `&mut` core and the synchronous device. Lock order is inode →
   filesystem. Writeback is a throttled thread; sequential reads read ahead;
   virtio-blk and NVMe flush commands are completion-waited barriers and
   shutdown flushes the cache.

## Consequences

- Commit cost is bounded by tree depth instead of tree size. The benchmark
  prints blocks written for one commit at 1k/10k/100k files; the number stays
  in the low tens.
- Free space is exact and auditable. cfsck can detect reachable-but-free and
  leaked extents; 10k snapshot cycles return to the baseline without a sweep.
- Snapshots still cost one superblock write; deleting one can free blocks in
  the same commit through promotion.
- Crash consistency is unchanged: old or new superblock, never a third state.
  Uncommitted new blocks are leaked, not reused; cfsck reports them.
- The writer is more code than the v1 rebuild: splits, merges, rebalances,
  parent lower-bound repair, and the space-map fixpoint at commit. The host
  crash injector, proptest model, and fuzz target are the safety net.
- The free-space commit is internally self-referential (free-tree nodes need
  blocks, and allocating blocks changes the free tree). The implementation
  reserves a metadata block pool and iterates the space→free-tree sync to a
  fixpoint with a bounded retry; a failure returns `NoSpace` and reloads
  rather than writing an inconsistent superblock.
- v1 images are unusable read-write. This is intentional; automatic migration
  is a separate offline tool.
- Rollback remains O(reachable blocks) because it rebuilds the space map. It
  is rare and bounded by the image, not a normal allocation path.

## Alternatives considered

- **Keep the rebuild writer and optimise the allocator.** Rejected: the block
  count is still O(n) per commit; no allocator change fixes that.
- **Journal the v1 tree rebuilds.** Rejected: a journal adds replay,
  checkpointing, and torn-write handling for a workload the COW path already
  handles.
- **Persistent per-block refcount tree (Btrfs-style).** Rejected for v2: a
  refcount update for every block write doubles the metadata writes. The
  birth/death dead-list reaches the same reuse guarantee with one record per
  freed extent and no per-block update on the write path. A future refcount
  tree could replace the dead-list behind the same key format if snapshot
  churn makes promotion expensive.
- **Fixed free bitmap.** Rejected: it contradicts the "no fixed tables"
  property, scales with device size on mount, and cannot express per-extent
  birth/death.
- **Automatic v1→v2 migration at mount.** Rejected: a v1 image has no birth
  information, so a safe migration must reconstruct reachability from all
  roots and rewrite every node and the free tree. Doing that during mount
  would either double the mount path or hide a long, failure-prone rewrite
  behind a read-write mount.
