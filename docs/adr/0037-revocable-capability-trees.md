# ADR-0037: Revocable capability delegation trees

- Status: accepted
- Date: 2026-12-01
- Phase: R5

## Context

Dropping a handle removed only that handle. A capability already duplicated,
sent over a channel, or inherited by a child process stayed live, so a parent
could not take authority back after a policy change or service restart.

## Decision

- Every handle slot carries a `CapToken`, a node in a delegation tree.
- A dup, channel transfer, or `proc_spawn` transfer creates a **child** token.
  Revoking a node walks its weak child list iteratively and marks the whole
  subtree revoked.
- A child keeps a strong reference to its parent; the parent keeps weak child
  links. This keeps an intermediate delegation node alive until its last
  descendant is gone, so revoking the root still reaches a copy whose immediate
  parent slot was dropped. There are no reference cycles.
- Handle resolution checks both the existing `(index, generation)` pair and
  revocation. `cap_revoke` clears the slot, bumps its generation, and returns
  `EBADF` afterwards.
- Channel messages carry the token with the object and rights; the receiver
  inserts a child of that token. Process spawn does the same for every
  `CapTransfer`.
- `cap_revoke` is syscall 66. Possession of the handle is the authority; no
  extra right is required.

## Consequences

Revocation is bounded by the number of live tokens and takes no process-table
lock, so it cannot invert the handle-table -> channel-queue lock order. A revoke
racing a transfer is closed by the ancestor check: if the parent is already
revoked, the new child is unusable even if the child list was stale. An
operation already in flight completes; the next resolve fails. Interrupting
in-flight syscalls is out of scope.

Host proptests cover revoked-subtree, unrelated-live, rights-never-grow, and
stale-handle-never-resolves invariants. qtest `r5` revokes a handle after
sending a copy over a channel and checks both copies.

## Alternatives rejected

- A process-wide revocation epoch (revokes unrelated capabilities).
- Parent-only checks with no child links (cannot invalidate already-delivered
  copies without walking every process table).
- Strong parent and strong child links (reference cycles).
