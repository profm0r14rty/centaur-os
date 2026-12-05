//! A capability-relative virtual filesystem for CentaurOS.
//!
//! There is deliberately no global root. A process receives a directory
//! [`FileHandle`] from its parent and every path lookup starts at that handle.
//! [`FileHandle::open_at`] implements `openat`-style resolution relative to a
//! directory capability, and `..` is rejected as soon as it would climb above
//! the capability it was given.
//!
//! The crate is `no_std` + `alloc`, contains no `unsafe`, and is tested on the
//! host. Kernel code is thin glue: it copies paths from user memory, resolves a
//! handle through the capability table, and calls into these types.
//!
//! # Layers
//!
//! * [`Node`] — the filesystem object interface (`lookup`, `read`, `write`,
//!   `readdir`, `stat`, `create`, `unlink`).
//! * [`FileHandle`] — a node plus a rights mask and a shared file offset.
//! * [`MountTable`] — child filesystems mounted on `(parent, name)` edges.
//! * [`tmpfs`] — a small in-memory filesystem used for initramfs and scratch.
//! * [`cpio`] — the `newc` archive reader/writer used to build the initramfs.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

#[cfg(test)]
#[path = "../../test-config.rs"]
mod test_config;

extern crate alloc;

pub mod cpio;
pub mod tmpfs;

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};

use centaur_cap::Rights;
use centaur_lock::SpinLock;

/// Maximum length of one path component, in bytes.
pub const NAME_MAX: usize = 255;
/// Maximum length of a whole path, in bytes.
pub const PATH_MAX: usize = 4096;

/// Why a filesystem operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    /// The name or path does not exist.
    NotFound,
    /// A path component is not a directory.
    NotDirectory,
    /// The operation requires a regular file.
    IsDirectory,
    /// The name already exists.
    Exists,
    /// A directory is not empty.
    NotEmpty,
    /// The capability does not grant the required right.
    Permission,
    /// The filesystem (or this node) is read-only.
    ReadOnly,
    /// A path or argument is malformed.
    InvalidArgument,
    /// A path component is too long.
    NameTooLong,
    /// The path climbs above the directory capability that started it.
    Escape,
    /// The filesystem is out of space.
    NoSpace,
    /// The underlying device or object reported an error.
    Io,
    /// The object type or operation is not supported.
    Unsupported,
}

/// The kind of a filesystem object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    /// A regular byte-addressable file.
    File,
    /// A directory that can contain other objects.
    Directory,
}

/// Metadata returned by [`Node::stat`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metadata {
    /// Stable inode number within the filesystem instance.
    pub ino: u64,
    /// Object kind.
    pub kind: FileType,
    /// File size in bytes (zero for directories).
    pub size: u64,
    /// Unix-style mode bits, including the file type.
    pub mode: u32,
}

/// One directory entry returned by [`Node::readdir`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// Entry name (never `.` or `..`).
    pub name: String,
    /// Object kind.
    pub kind: FileType,
    /// Inode number.
    pub ino: u64,
}

/// A filesystem object.
///
/// Implementations own their synchronisation: methods take `&self` and may be
/// called from more than one thread. A node never contains a parent pointer,
/// which is what makes escaping a directory capability impossible.
pub trait Node: Send + Sync + fmt::Debug {
    /// Look up `name` in this directory.
    fn lookup(&self, name: &str) -> Result<Arc<dyn Node>, FsError>;

    /// Read at most `buf.len()` bytes at `offset`. A short read means EOF.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, FsError>;

    /// Write `data` at `offset`, extending the file with zeroes if needed.
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize, FsError>;

    /// Return the entry at index `cursor`, or `None` at end-of-directory.
    fn readdir(&self, cursor: u64) -> Result<Option<DirEntry>, FsError>;

    /// Return this object's metadata.
    fn stat(&self) -> Metadata;

    /// Create `name` in this directory and return the new object.
    fn create(&self, name: &str, kind: FileType, mode: u32) -> Result<Arc<dyn Node>, FsError>;

    /// Remove `name` from this directory.
    fn unlink(&self, name: &str) -> Result<(), FsError>;

    /// Move `from` in this directory to `to` in `to_dir`.
    ///
    /// The default is [`FsError::Unsupported`], so a cross-filesystem move can
    /// never silently degrade into a copy. A filesystem overrides this only when
    /// both nodes belong to the same instance.
    fn rename(&self, from: &str, to_dir: &Arc<dyn Node>, to: &str) -> Result<(), FsError> {
        let _ = (from, to_dir, to);
        Err(FsError::Unsupported)
    }

    /// Create a hard link `to` in `to_dir` for `from` in this directory.
    ///
    /// The default is [`FsError::Unsupported`]. Directories are never hard
    /// linked, so the delegation graph cannot acquire a cycle through the VFS.
    fn link(&self, from: &str, to_dir: &Arc<dyn Node>, to: &str) -> Result<(), FsError> {
        let _ = (from, to_dir, to);
        Err(FsError::Unsupported)
    }

    /// Return this node as `Any` for filesystem-specific downcasts.
    ///
    /// Most nodes return `None`; the CentaurFS adapter in the kernel overrides
    /// it so snapshot syscalls can reach the underlying filesystem.
    fn as_any(&self) -> Option<&dyn core::any::Any> {
        None
    }
}

/// Where [`FileHandle::seek`] starts counting from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekFrom {
    /// An absolute offset from the start of the file.
    Start,
    /// A signed offset from the current position.
    Current,
    /// A signed offset from the end of the file.
    End,
}

/// A capability to a filesystem object.
///
/// The handle carries both the node pointer and the rights it was opened with.
/// Every operation re-checks the mask, so a handle passed around inside the
/// kernel can never perform an operation its opener did not request.
pub struct FileHandle {
    node: Arc<dyn Node>,
    rights: Rights,
    offset: AtomicU64,
}

impl fmt::Debug for FileHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileHandle")
            .field("node", &self.node)
            .field("rights", &self.rights)
            .field("offset", &self.offset.load(Ordering::Relaxed))
            .finish()
    }
}

impl FileHandle {
    /// Create a handle for `node` with `rights` and offset zero.
    pub fn new(node: Arc<dyn Node>, rights: Rights) -> Self {
        Self {
            node,
            rights,
            offset: AtomicU64::new(0),
        }
    }

    /// The rights carried by this handle.
    pub const fn rights(&self) -> Rights {
        self.rights
    }

    /// The underlying node (used by path resolution and the mount table).
    pub fn node(&self) -> &Arc<dyn Node> {
        &self.node
    }

    /// Read from the current offset and advance it by the byte count.
    pub fn read(&self, buf: &mut [u8]) -> Result<usize, FsError> {
        if !self.rights.contains(Rights::READ) {
            return Err(FsError::Permission);
        }
        let offset = self.offset.load(Ordering::Relaxed);
        let count = self.node.read_at(offset, buf)?;
        self.offset
            .store(offset.saturating_add(count as u64), Ordering::Relaxed);
        Ok(count)
    }

    /// Write at the current offset and advance it by the byte count.
    pub fn write(&self, data: &[u8]) -> Result<usize, FsError> {
        if !self.rights.contains(Rights::WRITE) {
            return Err(FsError::Permission);
        }
        let offset = self.offset.load(Ordering::Relaxed);
        let count = self.node.write_at(offset, data)?;
        self.offset
            .store(offset.saturating_add(count as u64), Ordering::Relaxed);
        Ok(count)
    }

    /// Reposition the file offset.
    pub fn seek(&self, from: SeekFrom, offset: i64) -> Result<u64, FsError> {
        let base = match from {
            SeekFrom::Start => 0,
            SeekFrom::Current => self.offset.load(Ordering::Relaxed),
            SeekFrom::End => self.node.stat().size,
        };
        let position = if offset >= 0 {
            base.checked_add(offset as u64)
        } else {
            base.checked_sub(offset.unsigned_abs())
        }
        .ok_or(FsError::InvalidArgument)?;
        self.offset.store(position, Ordering::Relaxed);
        Ok(position)
    }

    /// Return this object's metadata (requires `READ`).
    pub fn stat(&self) -> Result<Metadata, FsError> {
        if !self.rights.contains(Rights::READ) {
            return Err(FsError::Permission);
        }
        Ok(self.node.stat())
    }

    /// Return one directory entry (requires `READ` on a directory).
    pub fn readdir(&self, cursor: u64) -> Result<Option<DirEntry>, FsError> {
        if !self.rights.contains(Rights::READ) {
            return Err(FsError::Permission);
        }
        if self.node.stat().kind != FileType::Directory {
            return Err(FsError::NotDirectory);
        }
        self.node.readdir(cursor)
    }

    /// Open `path` relative to this directory capability.
    ///
    /// A leading `/` is interpreted relative to this handle, because the
    /// process has no global root. `..` may move back towards the starting
    /// directory but never above it. New handles are attenuated to this
    /// handle's rights.
    pub fn open_at(
        &self,
        path: &str,
        flags: u32,
        requested: Rights,
        mounts: &MountTable,
    ) -> Result<FileHandle, FsError> {
        if !self.rights.contains(Rights::READ) {
            return Err(FsError::Permission);
        }
        if self.node.stat().kind != FileType::Directory {
            return Err(FsError::NotDirectory);
        }
        if path.len() > PATH_MAX {
            return Err(FsError::NameTooLong);
        }
        let create = flags & OPEN_CREATE != 0;
        let want_directory = flags & OPEN_DIRECTORY != 0;

        let node = if create {
            if !self.rights.contains(Rights::WRITE) {
                return Err(FsError::Permission);
            }
            let (parent, name) = resolve_parent(&self.node, path, mounts)?;
            match parent.lookup(&name) {
                Ok(node) => node,
                Err(FsError::NotFound) => parent.create(&name, FileType::File, 0o644)?,
                Err(error) => return Err(error),
            }
        } else {
            resolve(&self.node, path, mounts)?
        };

        let metadata = node.stat();
        if want_directory && metadata.kind != FileType::Directory {
            return Err(FsError::NotDirectory);
        }
        Ok(FileHandle::new(node, self.rights & requested))
    }

    /// Create the final component of `path` as `kind`.
    ///
    /// Requires `WRITE` on this directory. Intermediate components must exist.
    pub fn create_at(
        &self,
        path: &str,
        kind: FileType,
        mode: u32,
        mounts: &MountTable,
    ) -> Result<(), FsError> {
        if !self.rights.contains(Rights::WRITE) {
            return Err(FsError::Permission);
        }
        let (parent, name) = resolve_parent(&self.node, path, mounts)?;
        parent.create(&name, kind, mode)?;
        Ok(())
    }

    /// Remove the final component of `path`.
    ///
    /// Requires `WRITE` on this directory.
    pub fn unlink_at(&self, path: &str, mounts: &MountTable) -> Result<(), FsError> {
        if !self.rights.contains(Rights::WRITE) {
            return Err(FsError::Permission);
        }
        let (parent, name) = resolve_parent(&self.node, path, mounts)?;
        parent.unlink(&name)
    }

    /// Move `from` in this directory to `to` in `to_dir`.
    ///
    /// Requires `WRITE` on **both** directory capabilities, so a caller that
    /// holds only one subtree cannot move an entry out of it. Both paths are
    /// resolved with their own capability as the root; neither may escape it.
    pub fn rename_at(
        &self,
        from: &str,
        to_dir: &FileHandle,
        to: &str,
        mounts: &MountTable,
    ) -> Result<(), FsError> {
        self.require_rename_rights(to_dir)?;
        let (from_parent, from_name) = resolve_parent(&self.node, from, mounts)?;
        let (to_parent, to_name) = resolve_parent(&to_dir.node, to, mounts)?;
        from_parent.rename(&from_name, &to_parent, &to_name)
    }

    /// Create a hard link `from` in this directory at `to` in `to_dir`.
    ///
    /// Requires `WRITE` on both directory capabilities for the same reason as
    /// [`FileHandle::rename_at`].
    pub fn link_at(
        &self,
        from: &str,
        to_dir: &FileHandle,
        to: &str,
        mounts: &MountTable,
    ) -> Result<(), FsError> {
        self.require_rename_rights(to_dir)?;
        let (from_parent, from_name) = resolve_parent(&self.node, from, mounts)?;
        let (to_parent, to_name) = resolve_parent(&to_dir.node, to, mounts)?;
        from_parent.link(&from_name, &to_parent, &to_name)
    }

    /// The shared authorisation check for rename and link.
    fn require_rename_rights(&self, to_dir: &FileHandle) -> Result<(), FsError> {
        if !self.rights.contains(Rights::WRITE) || !to_dir.rights.contains(Rights::WRITE) {
            return Err(FsError::Permission);
        }
        if self.node.stat().kind != FileType::Directory
            || to_dir.node.stat().kind != FileType::Directory
        {
            return Err(FsError::NotDirectory);
        }
        Ok(())
    }

    /// Create `name` in this directory (requires `WRITE` on a directory).
    pub fn create(&self, name: &str, kind: FileType, mode: u32) -> Result<Arc<dyn Node>, FsError> {
        if !self.rights.contains(Rights::WRITE) {
            return Err(FsError::Permission);
        }
        if self.node.stat().kind != FileType::Directory {
            return Err(FsError::NotDirectory);
        }
        validate_component(name)?;
        self.node.create(name, kind, mode)
    }

    /// Remove `name` from this directory (requires `WRITE` on a directory).
    pub fn unlink(&self, name: &str) -> Result<(), FsError> {
        if !self.rights.contains(Rights::WRITE) {
            return Err(FsError::Permission);
        }
        if self.node.stat().kind != FileType::Directory {
            return Err(FsError::NotDirectory);
        }
        validate_component(name)?;
        self.node.unlink(name)
    }
}

/// Open flag: the handle may read.
pub const OPEN_READ: u32 = 1 << 0;
/// Open flag: the handle may write.
pub const OPEN_WRITE: u32 = 1 << 1;
/// Open flag: create a regular file when the final component is missing.
pub const OPEN_CREATE: u32 = 1 << 2;
/// Open flag: fail unless the object is a directory.
pub const OPEN_DIRECTORY: u32 = 1 << 3;

/// Canonicalise and validate a path relative to a capability root.
///
/// The returned components still contain `..`; the walker below checks that a
/// directory exists before popping it. What this function proves up front is
/// that no `..` can walk above the capability, that the path (and every
/// component) fits the ABI limits, and that empty components and `.` cannot be
/// used to disguise either check.
fn canonical_components(path: &str) -> Result<Vec<&str>, FsError> {
    if path.as_bytes().contains(&0) {
        return Err(FsError::InvalidArgument);
    }
    if path.len() > PATH_MAX {
        return Err(FsError::NameTooLong);
    }
    let mut components = Vec::new();
    let mut depth = 0usize;
    for component in path.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            if depth == 0 {
                return Err(FsError::Escape);
            }
            depth -= 1;
            components.push(component);
            continue;
        }
        validate_component(component)?;
        depth += 1;
        components.push(component);
    }
    Ok(components)
}

/// Walk already-canonical components relative to `start`.
fn walk_components(
    start: &Arc<dyn Node>,
    components: &[&str],
    mounts: &MountTable,
) -> Result<Arc<dyn Node>, FsError> {
    let mut stack: Vec<Arc<dyn Node>> = Vec::with_capacity(components.len() + 1);
    stack.push(Arc::clone(start));
    for component in components {
        let current = stack.last().ok_or(FsError::Escape)?;
        if current.stat().kind != FileType::Directory {
            return Err(FsError::NotDirectory);
        }
        if *component == ".." {
            if stack.len() <= 1 {
                return Err(FsError::Escape);
            }
            stack.pop();
            continue;
        }
        let next = lookup_child(current, component, mounts)?;
        stack.push(next);
    }
    stack.pop().ok_or(FsError::Escape)
}

/// Resolve `path` relative to the directory `start`.
///
/// Every path is canonicalised first (see `canonical_components`), then
/// walked component by component. Components are checked as they are walked, so
/// a missing directory before a `..` is an error rather than a lexical no-op.
/// A `..` at `start` returns [`FsError::Escape`]; no lookup can reach above the
/// starting capability or a mount that is not below it.
pub fn resolve(
    start: &Arc<dyn Node>,
    path: &str,
    mounts: &MountTable,
) -> Result<Arc<dyn Node>, FsError> {
    let trailing_slash = path.ends_with('/');
    let components = canonical_components(path)?;
    let result = walk_components(start, &components, mounts)?;
    if trailing_slash && result.stat().kind != FileType::Directory {
        return Err(FsError::NotDirectory);
    }
    Ok(result)
}

/// Resolve every path component except the last, returning `(parent, name)`.
fn resolve_parent(
    start: &Arc<dyn Node>,
    path: &str,
    mounts: &MountTable,
) -> Result<(Arc<dyn Node>, String), FsError> {
    if path.ends_with('/') {
        return Err(FsError::InvalidArgument);
    }
    let mut components = canonical_components(path)?;
    let name = components.pop().ok_or(FsError::InvalidArgument)?;
    if name == ".." {
        return Err(FsError::InvalidArgument);
    }
    validate_component(name)?;
    let parent = walk_components(start, &components, mounts)?;
    if parent.stat().kind != FileType::Directory {
        return Err(FsError::NotDirectory);
    }
    Ok((parent, name.to_string()))
}

/// Look up one child, preferring a mount over the underlying directory entry.
fn lookup_child(
    parent: &Arc<dyn Node>,
    name: &str,
    mounts: &MountTable,
) -> Result<Arc<dyn Node>, FsError> {
    if let Some(root) = mounts.lookup(parent, name) {
        return Ok(root);
    }
    parent.lookup(name)
}

/// Reject names that could escape or confuse a directory.
fn validate_component(name: &str) -> Result<(), FsError> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(FsError::InvalidArgument);
    }
    if name.len() > NAME_MAX {
        return Err(FsError::NameTooLong);
    }
    if name.as_bytes().contains(&0) || name.contains('/') {
        return Err(FsError::InvalidArgument);
    }
    Ok(())
}

struct Mount {
    parent: Arc<dyn Node>,
    name: String,
    root: Arc<dyn Node>,
}

/// A table of filesystems mounted on `(parent node, name)` edges.
///
/// Keying on the parent node pointer means a mount is reached from any path
/// that walks through that directory, without a global path string.
pub struct MountTable {
    mounts: SpinLock<Vec<Mount>>,
}

impl MountTable {
    /// Create an empty mount table.
    pub const fn new() -> Self {
        Self {
            mounts: SpinLock::new(Vec::new()),
        }
    }

    /// Mount `root` at `name` below `parent`.
    pub fn mount(
        &self,
        parent: Arc<dyn Node>,
        name: &str,
        root: Arc<dyn Node>,
    ) -> Result<(), FsError> {
        validate_component(name)?;
        if parent.stat().kind != FileType::Directory || root.stat().kind != FileType::Directory {
            return Err(FsError::NotDirectory);
        }
        let mut mounts = self.mounts.lock();
        if mounts
            .iter()
            .any(|mount| Arc::ptr_eq(&mount.parent, &parent) && mount.name == name)
        {
            return Err(FsError::Exists);
        }
        mounts.push(Mount {
            parent,
            name: name.to_string(),
            root,
        });
        Ok(())
    }

    /// Remove the mount at `(parent, name)`.
    pub fn unmount(&self, parent: &Arc<dyn Node>, name: &str) -> Result<(), FsError> {
        let mut mounts = self.mounts.lock();
        let index = mounts
            .iter()
            .position(|mount| Arc::ptr_eq(&mount.parent, parent) && mount.name == name)
            .ok_or(FsError::NotFound)?;
        mounts.remove(index);
        Ok(())
    }

    /// Look up the filesystem mounted at `(parent, name)`.
    pub fn lookup(&self, parent: &Arc<dyn Node>, name: &str) -> Option<Arc<dyn Node>> {
        self.mounts
            .lock()
            .iter()
            .find(|mount| Arc::ptr_eq(&mount.parent, parent) && mount.name == name)
            .map(|mount| Arc::clone(&mount.root))
    }

    /// Number of mounted filesystems.
    pub fn len(&self) -> usize {
        self.mounts.lock().len()
    }

    /// Whether no filesystems are mounted.
    pub fn is_empty(&self) -> bool {
        self.mounts.lock().is_empty()
    }
}

impl Default for MountTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    fn error<T>(result: Result<T, crate::FsError>) -> crate::FsError {
        match result {
            Err(error) => error,
            Ok(_) => panic!("expected an error"),
        }
    }

    use super::*;
    use crate::tmpfs::TmpFs;

    fn setup() -> (Arc<dyn Node>, MountTable) {
        let fs = TmpFs::new();
        let root = fs.root_arc();
        let handle = FileHandle::new(Arc::clone(&root), Rights::all());
        handle
            .create("etc", FileType::Directory, 0o755)
            .expect("mkdir etc");
        handle
            .create("home", FileType::Directory, 0o755)
            .expect("mkdir home");
        let etc = resolve(&root, "etc", &MountTable::new()).expect("resolve etc");
        FileHandle::new(etc, Rights::all())
            .create("motd", FileType::File, 0o644)
            .expect("create motd");
        (root, MountTable::new())
    }

    #[test]
    fn resolves_relative_paths_and_dot() {
        let (root, mounts) = setup();
        assert!(resolve(&root, "etc/motd", &mounts).is_ok());
        assert!(resolve(&root, "./etc/./motd", &mounts).is_ok());
        assert!(resolve(&root, "//etc///motd", &mounts).is_ok());
        assert!(resolve(&root, "", &mounts).is_ok());
    }

    #[test]
    fn rejects_escape_above_the_starting_capability() {
        let (root, mounts) = setup();
        assert_eq!(error(resolve(&root, "..", &mounts)), FsError::Escape);
        assert_eq!(error(resolve(&root, "etc/../..", &mounts)), FsError::Escape);
        assert_eq!(error(resolve(&root, "../../etc", &mounts)), FsError::Escape);
        assert_eq!(error(resolve(&root, "/../etc", &mounts)), FsError::Escape);
        // `..` back towards the starting capability is fine.
        assert!(resolve(&root, "etc/../etc/motd", &mounts).is_ok());
        assert_eq!(
            error(resolve(&root, "etc/../../etc", &mounts)),
            FsError::Escape
        );
    }

    #[test]
    fn subdirectory_capability_cannot_escape_to_parent() {
        let (root, mounts) = setup();
        let etc = resolve(&root, "etc", &mounts).expect("etc");
        assert_eq!(error(resolve(&etc, "..", &mounts)), FsError::Escape);
        assert_eq!(error(resolve(&etc, "../home", &mounts)), FsError::Escape);
        // A handle rooted at `etc` still sees its own children.
        assert!(resolve(&etc, "motd", &mounts).is_ok());
    }

    #[test]
    fn absolute_paths_are_relative_to_the_capability() {
        let (root, mounts) = setup();
        let home = resolve(&root, "home", &mounts).expect("home");
        assert_eq!(
            error(resolve(&home, "/etc/motd", &mounts)),
            FsError::NotFound
        );
        assert!(resolve(&root, "/etc/motd", &mounts).is_ok());
    }

    #[test]
    fn rejects_malformed_components() {
        let (root, mounts) = setup();
        assert_eq!(
            error(resolve(&root, "etc/motd/", &mounts)),
            FsError::NotDirectory
        );
        assert_eq!(
            error(resolve(&root, &"x".repeat(NAME_MAX + 1), &mounts)),
            FsError::NameTooLong
        );
        assert_eq!(
            error(resolve(&root, &"a".repeat(PATH_MAX + 1), &mounts)),
            FsError::NameTooLong
        );
    }

    #[test]
    fn open_at_attenuates_rights() {
        let (root, mounts) = setup();
        let dir = FileHandle::new(root, Rights::READ | Rights::WRITE);
        let file = dir
            .open_at("etc/motd", 0, Rights::READ | Rights::WRITE, &mounts)
            .expect("open");
        assert_eq!(file.rights(), Rights::READ | Rights::WRITE);
        let read_only = dir
            .open_at("etc/motd", 0, Rights::READ, &mounts)
            .expect("open read-only");
        assert_eq!(read_only.rights(), Rights::READ);
        assert_eq!(error(read_only.write(b"x")), FsError::Permission);
    }

    #[test]
    fn create_flag_requires_write_and_creates_a_file() {
        let (root, mounts) = setup();
        let read_only = FileHandle::new(Arc::clone(&root), Rights::READ);
        assert_eq!(
            error(read_only.open_at("new", OPEN_CREATE, Rights::READ, &mounts)),
            FsError::Permission
        );
        let writable = FileHandle::new(Arc::clone(&root), Rights::READ | Rights::WRITE);
        let handle = writable
            .open_at("new", OPEN_CREATE | OPEN_WRITE, Rights::WRITE, &mounts)
            .expect("create");
        assert_eq!(handle.write(b"hi"), Ok(2));
    }

    #[test]
    fn mount_table_overrides_a_child_name() {
        let (root, mounts) = setup();
        let child_fs = TmpFs::new();
        let child_root = child_fs.root_arc();
        FileHandle::new(Arc::clone(&child_root), Rights::all())
            .create("mounted", FileType::File, 0o644)
            .expect("create");
        mounts
            .mount(Arc::clone(&root), "etc", Arc::clone(&child_root))
            .expect("mount");
        assert!(resolve(&root, "etc/mounted", &mounts).is_ok());
        assert_eq!(
            error(resolve(&root, "etc/motd", &mounts)),
            FsError::NotFound
        );
        assert_eq!(mounts.len(), 1);
        mounts.unmount(&root, "etc").expect("unmount");
        assert!(mounts.is_empty());
        assert!(resolve(&root, "etc/motd", &mounts).is_ok());
    }

    #[test]
    fn mount_table_rejects_duplicate_mounts() {
        let (root, _) = setup();
        let mounts = MountTable::new();
        let a = TmpFs::new();
        let b = TmpFs::new();
        mounts
            .mount(Arc::clone(&root), "mnt", a.root_arc())
            .expect("first");
        assert_eq!(
            error(mounts.mount(Arc::clone(&root), "mnt", b.root_arc())),
            FsError::Exists
        );
    }

    fn subtree_setup() -> (Arc<dyn Node>, MountTable) {
        let (root, mounts) = setup();
        let root_handle = FileHandle::new(Arc::clone(&root), Rights::all());
        let home = resolve(&root, "home", &mounts).expect("home");
        FileHandle::new(Arc::clone(&home), Rights::all())
            .create("alice", FileType::Directory, 0o755)
            .expect("alice");
        FileHandle::new(Arc::clone(&home), Rights::all())
            .create("bob", FileType::Directory, 0o755)
            .expect("bob");
        let alice = resolve(&root, "home/alice", &mounts).expect("alice");
        FileHandle::new(Arc::clone(&alice), Rights::all())
            .create("a", FileType::File, 0o644)
            .expect("a");
        FileHandle::new(alice, Rights::all())
            .create("d", FileType::Directory, 0o755)
            .expect("d");
        let bob = resolve(&root, "home/bob", &mounts).expect("bob");
        FileHandle::new(bob, Rights::all())
            .create("b", FileType::File, 0o644)
            .expect("b");
        let _ = root_handle;
        (root, mounts)
    }

    #[test]
    fn canonicalisation_rejects_parent_above_the_root_in_every_position() {
        let (root, mounts) = subtree_setup();
        let alice = resolve(&root, "home/alice", &mounts).expect("alice");
        for path in [
            "..",
            "../bob",
            "../bob/b",
            "a/../..",
            "a/../../bob",
            "//..//bob",
            "./../bob",
            "a/./../../bob",
        ] {
            assert_eq!(
                error(resolve(&alice, path, &mounts)),
                FsError::Escape,
                "{path}"
            );
        }
        // `..` back towards the capability root is still allowed.
        assert!(resolve(&alice, "d/../a", &mounts).is_ok());
        assert_eq!(
            error(resolve(&alice, "//a///", &mounts)),
            FsError::NotDirectory
        );
        assert_eq!(error(resolve(&alice, "....", &mounts)), FsError::NotFound);
        // A `..` after a file is a type error, not an escape.
        assert_eq!(
            error(resolve(&alice, "a/b/..", &mounts)),
            FsError::NotDirectory
        );
    }

    #[test]
    fn a_subtree_capability_cannot_reach_siblings_or_the_global_tree() {
        let (root, mounts) = subtree_setup();
        let alice = resolve(&root, "home/alice", &mounts).expect("alice");
        assert!(resolve(&alice, "a", &mounts).is_ok());
        assert_eq!(error(resolve(&alice, "../bob/b", &mounts)), FsError::Escape);
        assert_eq!(
            error(resolve(&alice, "../../etc", &mounts)),
            FsError::Escape
        );
        assert_eq!(error(resolve(&alice, "/etc", &mounts)), FsError::NotFound);
    }

    #[test]
    fn over_long_paths_and_components_fail_before_lookup() {
        let (root, mounts) = subtree_setup();
        let alice = resolve(&root, "home/alice", &mounts).expect("alice");
        assert_eq!(
            error(resolve(&alice, &"a".repeat(PATH_MAX + 1), &mounts)),
            FsError::NameTooLong
        );
        assert_eq!(
            error(resolve(&alice, &"a".repeat(NAME_MAX + 1), &mounts)),
            FsError::NameTooLong
        );
    }

    #[test]
    fn rename_requires_write_on_both_directory_capabilities() {
        let (root, mounts) = subtree_setup();
        let alice_read = FileHandle::new(
            resolve(&root, "home/alice", &mounts).expect("alice"),
            Rights::READ,
        );
        let alice_write = FileHandle::new(
            resolve(&root, "home/alice", &mounts).expect("alice"),
            Rights::READ | Rights::WRITE,
        );
        let bob_read = FileHandle::new(
            resolve(&root, "home/bob", &mounts).expect("bob"),
            Rights::READ,
        );
        assert_eq!(
            error(alice_read.rename_at("a", &alice_write, "b", &mounts)),
            FsError::Permission
        );
        assert_eq!(
            error(alice_write.rename_at("a", &bob_read, "a", &mounts)),
            FsError::Permission
        );
        // Both writable: the operation is allowed.
        alice_write
            .rename_at("a", &alice_write, "renamed", &mounts)
            .expect("rename in the same subtree");
        assert!(resolve(&root, "home/alice/renamed", &mounts).is_ok());
    }

    #[test]
    fn rename_of_a_directory_into_itself_is_rejected() {
        let (root, mounts) = subtree_setup();
        let home = FileHandle::new(
            resolve(&root, "home", &mounts).expect("home"),
            Rights::all(),
        );
        assert_eq!(
            error(home.rename_at("alice", &home, "alice/sub", &mounts)),
            FsError::InvalidArgument
        );
    }

    #[test]
    fn hard_links_need_write_on_both_sides_and_never_link_directories() {
        let (root, mounts) = subtree_setup();
        let alice = FileHandle::new(
            resolve(&root, "home/alice", &mounts).expect("alice"),
            Rights::READ | Rights::WRITE,
        );
        let bob_read = FileHandle::new(
            resolve(&root, "home/bob", &mounts).expect("bob"),
            Rights::READ,
        );
        assert_eq!(
            error(alice.link_at("a", &bob_read, "a", &mounts)),
            FsError::Permission
        );
        alice.link_at("a", &alice, "a2", &mounts).expect("link");
        assert!(resolve(&root, "home/alice/a2", &mounts).is_ok());
        assert_eq!(
            error(alice.link_at("..", &alice, "x", &mounts)),
            FsError::Escape
        );
        assert_eq!(
            error(alice.link_at(".", &alice, "x", &mounts)),
            FsError::InvalidArgument
        );
    }

    #[test]
    fn a_mount_below_the_capability_is_crossable_but_cannot_be_escaped() {
        let (root, mounts) = subtree_setup();
        let child_fs = TmpFs::new();
        let child_root = child_fs.root_arc();
        FileHandle::new(Arc::clone(&child_root), Rights::all())
            .create("mounted", FileType::File, 0o644)
            .expect("create");
        let alice = resolve(&root, "home/alice", &mounts).expect("alice");
        mounts
            .mount(Arc::clone(&alice), "mnt", Arc::clone(&child_root))
            .expect("mount");
        assert!(resolve(&alice, "mnt/mounted", &mounts).is_ok());
        // Crossing the mount is inside the subtree; `..` returns to alice.
        assert!(resolve(&alice, "mnt/../a", &mounts).is_ok());
        assert_eq!(
            error(resolve(&alice, "mnt/../../bob", &mounts)),
            FsError::Escape
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
        #[test]
        fn hostile_paths_never_panic(path in "[-./a-zA-Z0-9]{0,80}") {
            let (root, mounts) = setup();
            let _ = resolve(&root, &path, &mounts);
        }

        #[test]
        fn any_leading_parent_is_rejected(suffix in "[-./a-zA-Z0-9]{0,40}") {
            let (root, mounts) = setup();
            let path = alloc::format!("../{suffix}");
            assert_eq!(error(resolve(&root, &path, &mounts)), FsError::Escape);
        }

        #[test]
        fn a_subdirectory_capability_never_resolves_its_parent(
            prefix in "[a-z]{0,8}",
            suffix in "[a-z]{0,8}",
        ) {
            let (root, mounts) = setup();
            let etc = resolve(&root, "etc", &mounts).expect("etc");
            let path = alloc::format!("../{prefix}/{suffix}");
            assert_eq!(error(resolve(&etc, &path, &mounts)), FsError::Escape);
        }
    }
}
