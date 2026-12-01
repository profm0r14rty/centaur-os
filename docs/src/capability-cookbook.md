# Capability cookbook

This chapter collects the patterns CentaurOS uses to build confined services.
It is deliberately about the *shape* of authority, not about a particular
library API. The rules are enforced by `centaur-vfs`, `centaur-cap`, the scoped
`Net`/`Spawn` objects, and the launcher.

## 1. Least-privilege launch

A launch starts from a manifest request and a policy limit:

```text
granted = requested AND policy
```

The launcher never passes its own root capability to a child. It turns each
granted path into a **subtree directory capability**:

```text
open_at(root, "/home/alice", OPEN_DIRECTORY, READ | WRITE | DUP | TRANSFER)
```

The child receives that handle, not `/`. A path such as `../bob/b` is rejected
by the VFS because the capability has no parent pointer and `..` may not pop the
capability root. `/etc/secret` is simply not reachable: it is outside the
subtree.

Checklist:

- one capability per path, not one broad root;
- read-only when the manifest only asks to read;
- `DUP`/`TRANSFER` only when the child is meant to delegate;
- never transfer a writable parent to a child that should be confined.

## 2. Delegation

Delegation is a tree, not a copy of ambient authority. A child handle is created
with `cap_dup` or by sending/moving the handle over a channel:

```text
parent --dup--> child
parent --channel send--> child in another process
parent --proc_spawn transfer--> child process
```

Rights only decrease. If the parent has `READ|WRITE`, a duplicate asking for
`READ` gets `READ`; it can never ask for `WRITE` it did not have. A process that
receives a subtree capability can open descendants, but its `..` still stops at
that subtree root.

## 3. Revocation

A supervisor that can hand out authority must be able to take it back. Keep the
delegation root and call `cap_revoke` when the policy changes or a service is
retired:

```text
let supervisor = cap_dup(service_root, READ | WRITE | DUP | TRANSFER);
proc_spawn(..., supervisor, ...);
...
cap_revoke(service_root);   // dup, channel copies, and child copies all fail
```

Revocation walks the whole delegation subtree. Unrelated capabilities are not
affected. A revoked handle is indistinguishable from a stale handle: every
resolve returns `EBADF`.

Do not use revocation as a way to close a file. It removes authority; the file
object closes when the last handle to it is dropped.

## 4. Confinement

Confinement is a property of the capability graph:

| Boundary | Mechanism |
| --- | --- |
| Filesystem | subtree directory capability + canonical paths |
| Move/link | `WRITE` on **both** directory capabilities |
| Network | scoped `Net` capability (`CIDR:port` remote, listen ports) |
| Child programs | scoped `Spawn` capability (exact path or `dir/` prefix) |
| Tracing | `TRACE` right on a `Trace` capability |
| Processes | `WAIT`/`KILL` handles, never a raw pid |

A service that needs to read `/home/alice` and connect to one endpoint gets:

- a `READ` subtree capability rooted at `/home/alice`;
- a `Net` capability whose only rule is `10.0.2.2:80`;
- no spawn capability unless the manifest grants one;
- no trace capability unless the manifest grants one.

The launcher logs every denial `(capability, requested)` to the log service. A
required denial refuses the launch; an optional denial reduces it.

## 5. Testing the boundary

Every pattern has two tests:

- a host test in the pure crate (`centaur-vfs`, `centaur-cap`,
  `centaur-manifest`, `centaur-net`);
- a qtest that boots the kernel and drives the real syscall table.

The R5 qtest `r5` covers a subtree cap passed over a channel, a revoke after the
copy was delivered, a spawn capability that refuses a different program, and a
network capability that refuses a different port. Run it with:

```text
cargo xtask qtest --case r5
```

## Common mistakes

- **Passing the root "just in case".** That converts every later check into a
  suggestion. Pass the narrowest subtree.
- **Using `..` as a normalisation tool.** Normalise the requested path before
  lookup and reject any `..` that would leave the capability.
- **Forgetting the destination capability on rename.** Both ends need `WRITE`;
  one writable subtree is not authority over another.
- **Treating `net = true` as a scope.** A boolean is a request, not an
  allowlist. Use `net.remote` and `net.listen`.
- **Assuming revocation closes objects.** It invalidates handles; object
  lifetime is reference-counted separately.
