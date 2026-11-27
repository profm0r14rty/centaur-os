# ADR-0015: CentaurFS — CoW B+tree with Merkle checksums and retained-root snapshots

- Status: accepted
- Date: 2026-11-27
- Phase: 7

## Context

CentaurOS needs a real on-disk filesystem for MG 7.2–7.4. The constraints are
unusual compared with a general-purpose distribution:

- it must be crash-consistent without a journal replay dependency;
- it must be small enough to implement, review, and host-test thoroughly;
- it must expose cheap snapshots and rollback for the Phase 7 qtest;
- it must detect corruption and fail with `EIO`, not panic;
- it must run on the existing synchronous `BlockDevice` trait.

ext4's journal and block groups are a large amount of machinery for one writer.
Btrfs/ZFS offer far more than Phase 7 needs (multi-device, compression,
deduplication, send/receive) and bring corresponding complexity. A purpose-built
CoW B+tree keeps the invariant "old blocks are never modified" simple enough to
crash-test exhaustively.

## Decision

CentaurFS uses:

1. **4 KiB blocks** and two alternating superblock slots. Each slot carries a
   generation and CRC32C. Commit is: write new tree blocks, flush, then write
   the new superblock, flush. Mount picks the valid slot with the highest
   generation.
2. **One copy-on-write B+tree** keyed by `(inode, kind, offset)`. `kind`
   distinguishes inode records, data extents, directory entries, and free
   extents. The free-space tree is a second tree with the same node format and
   its root in the superblock.
3. **Extents** for file data: a logical range maps to a contiguous physical
   run. Sparse holes read as zero.
4. **Merkle checksums**: every parent pointer stores the CRC32C of the whole
   child block, and the superblock stores the root CRCs. A corrupt block is
   detected at the pointer that references it; scrub walks the same edges.
5. **Copy-on-write free-space tracking**: the free tree is updated in the same
   transaction as the main tree. A transaction reserves its worst-case block
   need before changing anything, so `ENOSPC` leaves the old state intact.
6. **Snapshots by retaining a root**: the superblock has a fixed-capacity
   descriptor table holding a root, free root, inode cursor, and free count.
   Create/list/delete are superblock operations, not tree copies.
7. **Mark-and-sweep reclamation with snapshots**: no persistent per-block
   refcount table. Blocks unreachable from the current root and all snapshot
   roots are rebuilt into the free tree on demand (delete, rollback, scrub, or
   low space). Until then they are leaked, not reused.
8. **Single writer**: one filesystem lock and one pending transaction. There is
   no multi-writer concurrency in 7.2/7.3.

## Consequences

- Crash consistency is a small, testable state machine rather than a journal.
- The host harness can abort after every write and check that both the old and
  new states are reachable and that no third state exists.
- Snapshot create is O(1) in data blocks. Delete/rollback can be O(allocated
  blocks) because of mark-and-sweep; this is documented and measured rather
  than hidden.
- The design deliberately gives up hard-link/refcount complexity, online
  resize, compression, and multi-device support. Those are not Phase 7 goals.
- If snapshot-heavy workloads make GC pauses unacceptable, a persistent
  refcount tree can be added behind the same key format and superblock version
  bump.
- The kernel integration in 7.4 must not grow a second metadata path: tools,
  kernel, and tests all use the same `centaur-fs` core with different
  `BlockDevice` implementations.
