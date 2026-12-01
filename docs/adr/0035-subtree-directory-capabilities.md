# ADR-0035: Subtree directory capabilities, rename, and link

- Status: accepted
- Date: 2026-12-01
- Phase: R5

## Context

`FileHandle` already rooted path resolution at a directory node and rejected
`..` above that node, but there was no `rename`/`link` and path
canonicalisation was spread across two resolvers. Moving a file was copy+unlink,
which is not atomic and made "did this stay inside the subtree?" a property of
each caller.

## Decision

- One canonicalisation function validates every path before lookup: reject NUL,
  paths over `PATH_MAX`, and components over `NAME_MAX`; ignore empty components
  and `.`; reject `..` as soon as it would pop above the capability root.
- Resolution still walks each retained component, so `a/../b` checks that `a`
  exists and is a directory.
- Mounts are keyed by `(parent node, name)`. A mount is crossed only while
  walking below the capability root; there is no parent pointer, so a mount
  above the root is unreachable.
- `Node` gained `rename`/`link` with an `Unsupported` default. `tmpfs` and
  CentaurFS implement them for nodes in the same filesystem instance; there is
  no hidden copy across filesystems.
- `FileHandle::rename_at`/`link_at` require `WRITE` on both directory
  capabilities. A confused deputy with one subtree capability cannot name a
  destination outside it.
- Directory-into-descendant rename is rejected by walking the source subtree.
- Syscalls `Rename` (64) and `Link` (65) copy both paths from user memory and
  map VFS errors through the existing table.

## Consequences

`mv` is atomic in the common case and falls back to copy+unlink only when the
VFS reports a cross-filesystem move. The authorisation rule is local and
testable: both ends need write authority, and each end is resolved under its own
root. A process that already holds a writable parent capability can still move a
file out of a child subtree; that is intended least privilege, and init must not
hand a child a writable parent.

## Alternatives rejected

- A global `rename(from_path, to_path)` resolved against an ambient root.
- Lexically rewriting `a/..` without checking that `a` exists.
- Silently copying across filesystems inside `rename`.
- Requiring only one directory capability and letting the VFS invent the other.
