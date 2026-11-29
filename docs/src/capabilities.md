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
KernelObject = Process(Arc<Process>) | Thread(Arc<Thread>)
             | Vmo(Arc<Vmo>) | Input(Arc<InputDevice>)
             | File(Arc<FileHandle>)
```

`Channel` and `Socket` variants are added later. Each `Process` owns one handle
table. `cap_dup`/`cap_drop`/`cap_info` resolve a handle in the current
process's table; `proc_spawn` populates the child's table with exactly the
capabilities its parent listed, each attenuated.

A `File` capability is a directory or file handle from the [capability-relative
VFS](./filesystems.md). PID 1's root directory is inserted as its first handle
(handle `0`); children receive a root capability from their parent. A process
has no ambient `/`, and dropping the last file handle closes the file.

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
