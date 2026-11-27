# ADR-0014: A capability-relative VFS with no global root

- Status: accepted
- Date: 2026-11-27
- Phase: 7

## Context

The capability model from Phase 5 says a process may only act on an object if
it holds a handle with the required right. A conventional Unix VFS undermines
that: `/` is ambient authority, every process can name every path, and `..`
walks to the global parent regardless of which directory the process was
supposed to be confined to.

Phase 7 also needs a place to put PID 1's first executable and data. The
bootloader can supply a cpio archive; the kernel should turn it into a
filesystem and hand the root to userspace without inventing a global namespace.

## Decision

1. **No global root.** The VFS resolves every path relative to a directory
   [`FileHandle`]. Absolute-looking paths are still relative to that handle.
2. **`..` may not escape the starting handle.** Resolution keeps the stack of
   directories visited during the lookup. `..` pops that stack; popping the
   starting handle is `EINVAL`. This also means a subdirectory capability is a
   real confinement boundary.
3. **Node objects have no parent pointer.** A node cannot walk upward, so there
   is no way to recover a parent that the caller was not given.
4. **Handles carry rights.** `FileHandle` stores a `Rights` mask and checks it
   on every operation. The process handle table checks its own mask as well, so
   `cap_dup` attenuation is enforced even though the object remembers the
   rights it was opened with.
5. **Mounts key on `(parent node, name)`.** There is no path-string mount
   table. A mount is visible wherever its parent directory is reachable.
6. **The initramfs is a read-only-to-the-boot-path tmpfs.** The kernel parses a
   cpio `newc` module, verifies it, reads `/bin/init` from the parsed tree, and
   passes the root as PID 1's first capability (handle `0`).
7. **No symlinks.** They are a path-escape and cycle hazard; adding them later
   requires an explicit resolution budget and a decision about whether a
   symlink may point outside its directory capability.

## Consequences

- The path resolver and tmpfs are pure host-testable code
  (`crates/centaur-vfs`), with proptests for hostile paths and malformed cpio.
- A process cannot name its way out of the tree it was given. Confinement is a
  property of the capability, not of an `chroot` flag.
- There is no `open`, `chdir`, or global cwd yet. Callers pass a directory
  handle and a relative path.
- The kernel must hand PID 1 its first handle deterministically. A fresh
  process has an empty table, so the kernel inserts the root first and the raw
  handle is `0`. Other processes use the handle value their parent transfers.
- Because `..` is defined by the visited stack rather than a parent pointer,
  `a/../b` checks that `a` exists and is a directory before returning to the
  starting directory. This differs from lexical normalisation, and is
  intentional: it avoids resolving paths that the process was never allowed to
  inspect.
