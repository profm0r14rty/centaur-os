# Filesystems

Phase 7 introduces CentaurOS's storage stack. The first milestone is a
capability-relative virtual filesystem (VFS), a RAM-backed `tmpfs`, and a cpio
`newc` initramfs that supplies PID 1.

## No global root

There is no kernel root directory that any process can name. A process receives
a **directory capability** from its parent, and every path is resolved relative
to that capability. PID 1 receives the initramfs root as its first handle (raw
handle `0`). A child receives whatever root capability its parent transfers in
`proc_spawn`.

This has two consequences:

* A process cannot open `/etc/passwd` unless its own root capability contains
  that name. Starting a service in a subdirectory is therefore a real
  confinement boundary, not a naming convention.
* `..` is resolved by walking back through the components already visited in
  *this* lookup. If that walk would climb above the starting capability, the
  lookup fails with `EINVAL` instead of silently escaping.

`openat`-style calls take an explicit directory handle. There is no `open`, no
`chdir`, and no implicit current working directory.

## The object model

`crates/centaur-vfs` is `no_std` + `alloc`, contains no `unsafe`, and is tested
on the host. Its central trait is:

```rust
pub trait Node: Send + Sync + Debug {
    fn lookup(&self, name: &str) -> Result<Arc<dyn Node>, FsError>;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, FsError>;
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize, FsError>;
    fn readdir(&self, cursor: u64) -> Result<Option<DirEntry>, FsError>;
    fn stat(&self) -> Metadata;
    fn create(&self, name: &str, kind: FileType, mode: u32)
        -> Result<Arc<dyn Node>, FsError>;
    fn unlink(&self, name: &str) -> Result<(), FsError>;
}
```

There are no symlinks, hard links, device nodes, or parent pointers yet. A
directory is a sorted `BTreeMap`, so `readdir` order is stable and does not
depend on hash seeds.

A [`FileHandle`] pairs a node with a `Rights` mask and an atomic offset:

* `read`/`write` require `READ`/`WRITE`;
* `readdir`/`stat` require `READ`;
* `open_at` requires `READ` on the starting directory, and `WRITE` to create;
* new handles are attenuated to the starting handle's rights.

The mask is checked again in the kernel against the process's handle table, so
`cap_dup`-style attenuation cannot be bypassed by the rights stored inside the
handle object.

## Mount table

A mount attaches a filesystem root to an existing `(parent node, name)` edge.
Lookups check the mount table before the underlying directory entry. Keying on
the parent object rather than a global path string means a mount is reached
from every path that walks through that directory, without introducing a root
namespace.

## tmpfs and initramfs

`tmpfs` stores file bytes in `Vec<u8>` and directory children in a `BTreeMap`.
Writes past the end zero-fill the gap. Removing a non-empty directory returns
`ENOTEMPTY`.

The initramfs is built by `xtask` as a cpio `newc` archive containing:

```text
bin/init
etc/hello.txt
```

The kernel parses the Limine module into a `tmpfs`, verifies that `bin/init`
and `etc/hello.txt` resolve and that `../etc/hello.txt` does **not**, reads the
ELF, and spawns PID 1 with the root directory as its bootstrap capability.

The cpio reader rejects truncated headers and data, non-UTF-8 names, embedded
NULs, unsupported object types, `..` components, and duplicate files. The
encoder used by `xtask` is the same host code, so the archive format is tested
round-trip.

## System calls

| Number | Name | Arguments |
| --- | --- | --- |
| 13 | `open_at` | `(dir handle, path ptr, path len, flags, rights)` |
| 14 | `read` | `(file handle, buffer ptr, length)` |
| 15 | `write` | `(file handle, buffer ptr, length)` |
| 16 | `seek` | `(file handle, offset, whence)` |
| 17 | `stat` | `(file handle, FileStat ptr)` |
| 18 | `readdir` | `(dir handle, cursor, buffer ptr, length)` |
| 64 | `rename` | `(old dir, old path, old len, new dir, new path, new len)` |
| 65 | `link` | `(old dir, old path, old len, new dir, new path, new len)` |

`close` is deliberately absent: dropping the capability with `cap_drop` is the
only way to close a file, and the last `Arc<FileHandle>` reference releases the
node.

`readdir` writes a 16-byte `DirEntryHeader` (`ino`, `kind`, `name_len`)
followed by the name, and returns the next cursor. A zero return means
end-of-directory.

## Host tests

The VFS tests cover:

* relative paths, `.`, repeated `/`, and an empty path;
* `..` back towards the start and rejection of any escape, including for a
  subdirectory capability;
* absolute-looking paths being relative to the capability;
* malicious component lengths, trailing slashes on files, and NUL/slash names;
* rights attenuation and create-without-`WRITE`;
* `..` in every position, repeated slashes, and over-long paths/components;
* rename/link with `WRITE` on both directory capabilities, and refusal with
  either side read-only;
* directory-into-descendant rename rejection;
* mount crossing below a capability and `..` back to the subtree root;
* cpio round-trip, truncation, malformed fields, duplicate paths, and
  unsupported object types;
* proptests for hostile paths and arbitrary cpio bytes.

The qtest boot prints `QTEST: initramfs ok`, `QTEST: vfs ok`, and
`QTEST: initramfs read ok bytes=20` after PID 1 reads `etc/hello.txt`. The
`r5` qtest passes an `etc` subtree capability over a channel, reopens
`hello.txt` through the received handle, rejects `../bin/init`, and renames
inside the subtree only.

## CentaurFS roots

When a block device is present and the kernel command line asks for it
(`root=virtio` or `root=nvme`), the bootstrap root is a CentaurFS mount instead
of the cpio tmpfs. The same capability rules apply: PID 1 gets the CentaurFS
root as handle 0 and opens `bin/init`, `etc/hello.txt`, and any persistent
files relative to it. If the mount fails, the cpio initramfs is the fallback.

See [CentaurFS](./centaurfs.md) for the on-disk format, snapshots, integrity,
page cache, and tools.
