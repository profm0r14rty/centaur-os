# Capabilities

CentaurOS replaces POSIX ambient authority with an explicit capability model:
a process can only act on a kernel object if it holds a handle to it, and that
handle grants a specific set of rights. There is no global namespace, no raw
pid-based access, and no way for a process to invent an authority it was not
given.

## Handles

A [`Handle`] is a `(index, generation)` pair, packed into a single 64-bit value
(index in the low 32 bits, generation in the high 32 bits). The generation
makes a stale handle inert: dropping a handle bumps its slot's generation, so
an old handle can never alias a later object that reuses the slot. Every
operation resolves through the handle table; nothing operates on a raw id.

## Rights

A handle carries a [`Rights`] bitmask:

| Bit | Right | Meaning |
| --- | --- | --- |
| 0 | `READ` | Read access |
| 1 | `WRITE` | Write access |
| 2 | `MAP` | Map the object into an address space |
| 3 | `DUP` | Duplicate the handle |
| 4 | `TRANSFER` | Transfer the handle to another process |
| 5 | `WAIT` | Wait on the object |
| 6 | `SIGNAL` | Signal the object |
| 7 | `KILL` | Terminate the object's process or thread |
| 8 | `CONNECT` | Connect a socket |
| 9 | `ACCEPT` | Accept a connection |
| 10 | `SEND` | Send on a socket |
| 11 | `RECV` | Receive from a socket |
| 12 | `BIND` | Bind a socket to a port |
| 13 | `LISTEN` | Listen on a socket |
| 14 | `TRACE` | Control and read Hoofprint traces and crash records |

**Rights can only decrease.** `cap_dup` and `cap_restrict` both compute the
intersection of the old rights with a mask, which can only clear bits. There
is no operation that grants a right a handle does not already have. This
invariant is enforced by construction in `centaur-cap` and checked by a
proptest that runs random dup/drop/restrict sequences.

## Kernel objects and the handle table

A [`HandleTable`] is generic over its object type and lives in `centaur-cap`
so it can be tested on the host. The kernel instantiates it with
[`KernelObject`], an enum of reference-counted objects:

```text
KernelObject = Process | Thread | Vmo | Input | File | Channel | Signal
             | Ring | Net | Socket | Trace | Spawn
```

Each `Process` owns one handle table. `cap_dup`/`cap_drop`/`cap_info`/
`cap_revoke` resolve a handle in the current process's table; `proc_spawn`
populates the child's table with exactly the capabilities its parent listed,
each attenuated.

A `File` capability is a directory or file handle from the [capability-relative
VFS](./filesystems.md). PID 1's root directory is inserted as its first handle
(handle `0`); children receive a subtree capability from their parent, not the
root. A process has no ambient `/`, and dropping the last file handle closes the
file.

## Subtree directory capabilities

A directory capability is a real subtree root. `open_at` can derive a
capability for any descendant with rights intersected with the parent's, but no
lookup can climb above the capability: `..` at the root is `EINVAL`, nodes have
no parent pointer, and mounts are keyed by `(parent node, name)` so a mount above
the root is unreachable. Paths are canonicalised before lookup: empty
components and `.` are ignored, repeated slashes collapse, and a `..` that would
pop the root is rejected. Components longer than `NAME_MAX` and paths longer
than `PATH_MAX` fail before any node is touched.

`rename` and `link` require `WRITE` on **both** directory capabilities. A
process holding only one subtree cannot name a destination outside it, so a
confused deputy cannot move or link an entry out of its confinement. A directory
cannot be renamed into its own descendant.

## Revocation

Handles form a delegation tree. Duplicating a handle, sending it over a channel,
or transferring it to a child process creates a child delegation node.
`cap_revoke(handle)` invalidates that node and every node below it, including
copies already delivered to another process. Unrelated capabilities, ancestors,
and siblings are unaffected. A revoked handle behaves exactly like a stale one:
`cap_info`, reads, writes, and every other resolve return `EBADF`.

Dropping a handle is not revocation: it removes only that handle. Revocation
does not close the underlying object; object lifetime is reference-counted.

## Scoped network and spawn capabilities

A `Net` capability may carry a remote allowlist of `CIDR:port` rules and a list
of listen ports. Sockets inherit the scope and check it on connect/bind/listen.
A `Spawn` capability carries program paths; a non-PID-1 `proc_spawn` must
present one and the kernel checks the requested program before loading it.

A denied capability right, net-scope rule, spawn allowlist entry, or filesystem
permission returns `ECAPDENIED` (errno 1000), distinct from `EINVAL`. Tools
print `permission denied by policy: <rule>` so a policy denial cannot be
confused with a malformed request. The manifest and policy language is
documented in the [manifest reference](./manifests.md).

## Process lifecycle

`proc_spawn(vmo_handle, caps[])` loads a child from a VMO and hands it only the
listed capabilities. `wait` requires a `WAIT` handle and reaps a zombie child;
`kill` requires a `KILL` handle. When a process exits it becomes a zombie until
reaped, and its children are reparented to init (PID 1).

## Host testing

`crates/centaur-cap` is a `no_std` crate with unit tests and a proptest. The
proptest asserts two invariants over random operations:

1. no live handle's rights ever exceed the rights it was created with;
2. a dropped handle never resolves, even after its slot is reused.
