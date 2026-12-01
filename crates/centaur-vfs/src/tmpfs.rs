//! A small in-memory filesystem (`tmpfs`).
//!
//! Nodes live in a single address space and are reference-counted. Directories
//! are sorted [`BTreeMap`]s so `readdir` has a stable order. There are no parent
//! pointers, hard links, or symlinks.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use centaur_lock::SpinLock;

use crate::cpio;
use crate::{DirEntry, FileType, FsError, Metadata, Node};

/// Shared filesystem identity: inode allocation and a stable filesystem id.
#[derive(Debug)]
struct Identity {
    next_ino: AtomicU64,
}

impl Identity {
    fn new() -> Self {
        Self {
            next_ino: AtomicU64::new(2),
        }
    }

    fn allocate(&self) -> u64 {
        self.next_ino.fetch_add(1, Ordering::Relaxed)
    }
}

#[derive(Debug)]
struct NodeState {
    data: Vec<u8>,
    children: BTreeMap<String, Arc<dyn Node>>,
}

/// A tmpfs node.
#[derive(Debug)]
pub struct TmpNode {
    identity: Arc<Identity>,
    ino: u64,
    kind: FileType,
    mode: u32,
    state: SpinLock<NodeState>,
}

impl TmpNode {
    fn new(identity: Arc<Identity>, ino: u64, kind: FileType, mode: u32, data: Vec<u8>) -> Self {
        Self {
            identity,
            ino,
            kind,
            mode,
            state: SpinLock::new(NodeState {
                data,
                children: BTreeMap::new(),
            }),
        }
    }

    fn require_file(&self) -> Result<(), FsError> {
        if self.kind == FileType::File {
            Ok(())
        } else {
            Err(FsError::IsDirectory)
        }
    }

    fn require_directory(&self) -> Result<(), FsError> {
        if self.kind == FileType::Directory {
            Ok(())
        } else {
            Err(FsError::NotDirectory)
        }
    }
}

impl Node for TmpNode {
    fn lookup(&self, name: &str) -> Result<Arc<dyn Node>, FsError> {
        self.require_directory()?;
        let state = self.state.lock();
        state.children.get(name).cloned().ok_or(FsError::NotFound)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        self.require_file()?;
        let state = self.state.lock();
        let start = usize::try_from(offset).map_err(|_| FsError::InvalidArgument)?;
        if start >= state.data.len() {
            return Ok(0);
        }
        let count = buf.len().min(state.data.len() - start);
        buf[..count].copy_from_slice(&state.data[start..start + count]);
        Ok(count)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        self.require_file()?;
        let start = usize::try_from(offset).map_err(|_| FsError::InvalidArgument)?;
        let end = start
            .checked_add(data.len())
            .ok_or(FsError::InvalidArgument)?;
        let mut state = self.state.lock();
        if state.data.len() < end {
            state.data.resize(end, 0);
        }
        state.data[start..end].copy_from_slice(data);
        Ok(data.len())
    }

    fn readdir(&self, cursor: u64) -> Result<Option<DirEntry>, FsError> {
        self.require_directory()?;
        let state = self.state.lock();
        let index = usize::try_from(cursor).map_err(|_| FsError::InvalidArgument)?;
        let Some((name, node)) = state.children.iter().nth(index) else {
            return Ok(None);
        };
        let metadata = node.stat();
        Ok(Some(DirEntry {
            name: name.clone(),
            kind: metadata.kind,
            ino: metadata.ino,
        }))
    }

    fn stat(&self) -> Metadata {
        let size = match self.kind {
            FileType::File => self.state.lock().data.len() as u64,
            FileType::Directory => 0,
        };
        let type_bits = match self.kind {
            FileType::File => 0o100000,
            FileType::Directory => 0o040000,
        };
        Metadata {
            ino: self.ino,
            kind: self.kind,
            size,
            mode: type_bits | (self.mode & 0o7777),
        }
    }

    fn create(&self, name: &str, kind: FileType, mode: u32) -> Result<Arc<dyn Node>, FsError> {
        self.require_directory()?;
        validate_name(name)?;
        let mut state = self.state.lock();
        if state.children.contains_key(name) {
            return Err(FsError::Exists);
        }
        let ino = self.identity.allocate();
        let node: Arc<dyn Node> = Arc::new(TmpNode::new(
            Arc::clone(&self.identity),
            ino,
            kind,
            mode,
            Vec::new(),
        ));
        state.children.insert(name.to_string(), Arc::clone(&node));
        Ok(node)
    }

    fn unlink(&self, name: &str) -> Result<(), FsError> {
        self.require_directory()?;
        validate_name(name)?;
        let mut state = self.state.lock();
        let Some(node) = state.children.get(name) else {
            return Err(FsError::NotFound);
        };
        if node.stat().kind == FileType::Directory && !is_empty_directory(node) {
            return Err(FsError::NotEmpty);
        }
        state.children.remove(name);
        Ok(())
    }

    fn rename(&self, from: &str, to_dir: &Arc<dyn Node>, to: &str) -> Result<(), FsError> {
        self.require_directory()?;
        validate_name(from)?;
        validate_name(to)?;
        let Some(target) = to_dir
            .as_any()
            .and_then(|any| any.downcast_ref::<TmpNode>())
        else {
            return Err(FsError::Unsupported);
        };
        if !Arc::ptr_eq(&self.identity, &target.identity) {
            return Err(FsError::Unsupported);
        }
        target.require_directory()?;
        let source = self.lookup(from)?;
        if source.stat().kind == FileType::Directory && subtree_contains(&source, to_dir) {
            return Err(FsError::InvalidArgument);
        }
        if core::ptr::eq(self, target) {
            let mut state = self.state.lock();
            if state.children.contains_key(to) {
                return Err(FsError::Exists);
            }
            let Some(node) = state.children.remove(from) else {
                return Err(FsError::NotFound);
            };
            state.children.insert(to.to_string(), node);
            return Ok(());
        }
        if (self as *const TmpNode) < (target as *const TmpNode) {
            let mut first = self.state.lock();
            let mut second = target.state.lock();
            move_entry(&mut first, &mut second, from, to)
        } else {
            let mut first = target.state.lock();
            let mut second = self.state.lock();
            move_entry(&mut second, &mut first, from, to)
        }
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }

    fn link(&self, from: &str, to_dir: &Arc<dyn Node>, to: &str) -> Result<(), FsError> {
        self.require_directory()?;
        validate_name(from)?;
        validate_name(to)?;
        let Some(target) = to_dir
            .as_any()
            .and_then(|any| any.downcast_ref::<TmpNode>())
        else {
            return Err(FsError::Unsupported);
        };
        if !Arc::ptr_eq(&self.identity, &target.identity) {
            return Err(FsError::Unsupported);
        }
        target.require_directory()?;
        if core::ptr::eq(self, target) {
            let mut state = self.state.lock();
            let Some(node) = state.children.get(from) else {
                return Err(FsError::NotFound);
            };
            if node.stat().kind != FileType::File {
                return Err(FsError::IsDirectory);
            }
            if state.children.contains_key(to) {
                return Err(FsError::Exists);
            }
            let node = Arc::clone(node);
            state.children.insert(to.to_string(), node);
            return Ok(());
        }
        if (self as *const TmpNode) < (target as *const TmpNode) {
            let first = self.state.lock();
            let mut second = target.state.lock();
            link_entry(&first, &mut second, from, to)
        } else {
            let mut first = target.state.lock();
            let second = self.state.lock();
            link_entry(&second, &mut first, from, to)
        }
    }
}

fn is_empty_directory(node: &Arc<dyn Node>) -> bool {
    matches!(node.readdir(0), Ok(None))
}

/// Whether `candidate` is `root` or inside its subtree.
///
/// Used to reject `rename("dir", dir, "x/sub")`, which would detach a
/// directory from the tree. The walk is bounded and never crosses a mount
/// because it uses the node interface directly.
fn subtree_contains(root: &Arc<dyn Node>, candidate: &Arc<dyn Node>) -> bool {
    let mut stack: Vec<Arc<dyn Node>> = alloc::vec![Arc::clone(root)];
    let mut visited = 0usize;
    while let Some(node) = stack.pop() {
        if Arc::ptr_eq(&node, candidate) {
            return true;
        }
        visited += 1;
        if visited > 4096 || node.stat().kind != FileType::Directory {
            continue;
        }
        let mut cursor = 0;
        while let Ok(Some(entry)) = node.readdir(cursor) {
            if let Ok(child) = node.lookup(&entry.name) {
                stack.push(child);
            }
            cursor += 1;
        }
    }
    false
}

/// Move one entry between two tmpfs directory states.
fn move_entry(
    source: &mut NodeState,
    target: &mut NodeState,
    from: &str,
    to: &str,
) -> Result<(), FsError> {
    if target.children.contains_key(to) {
        return Err(FsError::Exists);
    }
    let Some(node) = source.children.remove(from) else {
        return Err(FsError::NotFound);
    };
    target.children.insert(to.to_string(), node);
    Ok(())
}

/// Insert a second name for one tmpfs node.
fn link_entry(
    source: &NodeState,
    target: &mut NodeState,
    from: &str,
    to: &str,
) -> Result<(), FsError> {
    let Some(node) = source.children.get(from) else {
        return Err(FsError::NotFound);
    };
    if node.stat().kind != FileType::File {
        return Err(FsError::IsDirectory);
    }
    if target.children.contains_key(to) {
        return Err(FsError::Exists);
    }
    target.children.insert(to.to_string(), Arc::clone(node));
    Ok(())
}

fn validate_name(name: &str) -> Result<(), FsError> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(FsError::InvalidArgument);
    }
    if name.len() > crate::NAME_MAX {
        return Err(FsError::NameTooLong);
    }
    if name.contains('/') || name.as_bytes().contains(&0) {
        return Err(FsError::InvalidArgument);
    }
    Ok(())
}

/// A tmpfs instance.
#[derive(Debug)]
pub struct TmpFs {
    identity: Arc<Identity>,
    root: Arc<TmpNode>,
}

impl TmpFs {
    /// Create an empty filesystem with a directory root.
    pub fn new() -> Self {
        let identity = Arc::new(Identity::new());
        let root = Arc::new(TmpNode::new(
            Arc::clone(&identity),
            1,
            FileType::Directory,
            0o755,
            Vec::new(),
        ));
        Self { identity, root }
    }

    /// The root directory.
    pub fn root(&self) -> &Arc<TmpNode> {
        &self.root
    }

    /// The root directory as a node trait object.
    pub fn root_arc(&self) -> Arc<dyn Node> {
        self.root.clone()
    }

    /// Create a filesystem from a cpio `newc` archive.
    ///
    /// Directories listed in the archive are created in order; a parent is
    /// created automatically if the archive omits it. Duplicate paths and
    /// unsupported object types are rejected.
    pub fn from_cpio(data: &[u8]) -> Result<Self, FsError> {
        let fs = Self::new();
        for entry in cpio::parse(data)? {
            let mode = entry.mode;
            let kind = match mode & 0o170000 {
                0o040000 => FileType::Directory,
                0o100000 => FileType::File,
                _ => return Err(FsError::Unsupported),
            };
            let components = normalize_archive_path(entry.name)?;
            if components.is_empty() {
                continue;
            }
            fs.insert(&components, kind, mode & 0o7777, entry.data)?;
        }
        Ok(fs)
    }

    /// Insert `kind` at `path`, creating missing parent directories.
    ///
    /// This is a convenience for initramfs construction and host tests; it is
    /// not exposed through a capability.
    pub fn insert(
        &self,
        components: &[&str],
        kind: FileType,
        mode: u32,
        data: &[u8],
    ) -> Result<(), FsError> {
        let Some((name, parents)) = components.split_last() else {
            return Err(FsError::InvalidArgument);
        };
        let mut directory = self.root_arc();
        for component in parents {
            directory = match directory.lookup(component) {
                Ok(node) => {
                    if node.stat().kind != FileType::Directory {
                        return Err(FsError::NotDirectory);
                    }
                    node
                }
                Err(FsError::NotFound) => {
                    directory.create(component, FileType::Directory, 0o755)?
                }
                Err(error) => return Err(error),
            };
        }
        match directory.lookup(name) {
            Ok(node) => {
                if node.stat().kind != kind {
                    return Err(FsError::Exists);
                }
                if kind == FileType::File {
                    return Err(FsError::Exists);
                }
                Ok(())
            }
            Err(FsError::NotFound) => {
                let node = directory.create(name, kind, mode)?;
                if kind == FileType::File {
                    node.write_at(0, data)?;
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Create a file at `path` and fill it with `data` (test/setup helper).
    pub fn create_file(&self, path: &str, data: &[u8]) -> Result<(), FsError> {
        let components = normalize_archive_path(path)?;
        self.insert(&components, FileType::File, 0o644, data)
    }

    /// Create a directory at `path` (test/setup helper).
    pub fn create_dir(&self, path: &str) -> Result<(), FsError> {
        let components = normalize_archive_path(path)?;
        self.insert(&components, FileType::Directory, 0o755, &[])
    }

    /// Number of nodes allocated by this filesystem.
    pub fn node_count(&self) -> u64 {
        self.identity.next_ino.load(Ordering::Relaxed)
    }
}

impl Default for TmpFs {
    fn default() -> Self {
        Self::new()
    }
}

/// Split an archive path into safe components.
fn normalize_archive_path(path: &str) -> Result<Vec<&str>, FsError> {
    let mut components = Vec::new();
    for component in path.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return Err(FsError::Escape);
        }
        validate_name(component)?;
        components.push(component);
    }
    Ok(components)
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
    use crate::FileHandle;
    use centaur_cap::Rights;

    #[test]
    fn create_write_read_unlink() {
        let fs = TmpFs::new();
        let root = fs.root_arc();
        let handle = FileHandle::new(Arc::clone(&root), Rights::all());
        let file = handle
            .create("hello", FileType::File, 0o644)
            .expect("create");
        assert_eq!(file.write_at(0, b"hello"), Ok(5));
        assert_eq!(file.read_at(0, &mut [0; 3]), Ok(3));
        let mut buffer = [0u8; 8];
        assert_eq!(file.read_at(2, &mut buffer), Ok(3));
        assert_eq!(&buffer[..3], b"llo");
        assert_eq!(file.read_at(100, &mut buffer), Ok(0));
        let stat = file.stat();
        assert_eq!(stat.kind, FileType::File);
        assert_eq!(stat.size, 5);
        assert_eq!(handle.unlink("hello"), Ok(()));
        assert_eq!(error(resolve_name(&root, "hello")), FsError::NotFound);
    }

    fn resolve_name(root: &Arc<dyn Node>, name: &str) -> Result<Arc<dyn Node>, FsError> {
        root.lookup(name)
    }

    #[test]
    fn write_beyond_end_zero_fills() {
        let fs = TmpFs::new();
        let root = fs.root_arc();
        let file = FileHandle::new(root, Rights::all())
            .create("sparse", FileType::File, 0o644)
            .expect("create");
        assert_eq!(file.write_at(4, b"xy"), Ok(2));
        let mut buffer = [0xFFu8; 6];
        assert_eq!(file.read_at(0, &mut buffer), Ok(6));
        assert_eq!(&buffer, b"\0\0\0\0xy");
    }

    #[test]
    fn directories_sort_and_refuse_nonempty_unlink() {
        let fs = TmpFs::new();
        let root = fs.root_arc();
        let handle = FileHandle::new(Arc::clone(&root), Rights::all());
        let dir = handle
            .create("dir", FileType::Directory, 0o755)
            .expect("mkdir");
        assert_eq!(
            error(dir.create("..", FileType::File, 0o644)),
            FsError::InvalidArgument
        );
        let dir_handle = FileHandle::new(Arc::clone(&dir), Rights::all());
        dir_handle.create("b", FileType::File, 0o644).expect("b");
        dir_handle.create("a", FileType::File, 0o644).expect("a");
        let first = dir.readdir(0).expect("readdir").expect("entry");
        assert_eq!(first.name, "a");
        let second = dir.readdir(1).expect("readdir").expect("entry");
        assert_eq!(second.name, "b");
        assert!(dir.readdir(2).expect("readdir").is_none());
        assert_eq!(error(handle.unlink("dir")), FsError::NotEmpty);
        dir_handle.unlink("b").expect("unlink b");
        dir_handle.unlink("a").expect("unlink a");
        handle.unlink("dir").expect("unlink dir");
    }

    #[test]
    fn files_do_not_act_as_directories() {
        let fs = TmpFs::new();
        let root = fs.root_arc();
        let handle = FileHandle::new(root, Rights::all());
        let file = handle
            .create("file", FileType::File, 0o644)
            .expect("create");
        assert_eq!(error(file.lookup("x")), FsError::NotDirectory);
        assert_eq!(
            error(file.create("x", FileType::File, 0o644)),
            FsError::NotDirectory
        );
        assert_eq!(error(file.readdir(0)), FsError::NotDirectory);
        let dir = handle
            .create("dir", FileType::Directory, 0o755)
            .expect("mkdir");
        assert_eq!(error(dir.read_at(0, &mut [0; 1])), FsError::IsDirectory);
        assert_eq!(error(dir.write_at(0, b"x")), FsError::IsDirectory);
    }

    #[test]
    fn cpio_round_trip_builds_a_tree() {
        let archive = cpio::encode(&[
            cpio::Entry {
                name: "bin",
                mode: 0o040755,
                data: &[],
            },
            cpio::Entry {
                name: "bin/init",
                mode: 0o100755,
                data: b"ELF",
            },
            cpio::Entry {
                name: "etc",
                mode: 0o040755,
                data: &[],
            },
            cpio::Entry {
                name: "etc/hello.txt",
                mode: 0o100644,
                data: b"hello from userland\n",
            },
        ]);
        let fs = TmpFs::from_cpio(&archive).expect("parse archive");
        let root = fs.root_arc();
        let handle = FileHandle::new(root, Rights::all());
        let file = handle
            .open_at("etc/hello.txt", 0, Rights::READ, &crate::MountTable::new())
            .expect("open");
        let mut buffer = [0u8; 32];
        let count = file.read(&mut buffer).expect("read");
        assert_eq!(&buffer[..count], b"hello from userland\n");
    }

    #[test]
    fn cpio_rejects_escape_paths_and_duplicates() {
        let escape = cpio::encode(&[cpio::Entry {
            name: "../evil",
            mode: 0o100644,
            data: b"x",
        }]);
        assert_eq!(error(TmpFs::from_cpio(&escape)), FsError::Escape);

        let duplicate = cpio::encode(&[
            cpio::Entry {
                name: "a",
                mode: 0o100644,
                data: b"x",
            },
            cpio::Entry {
                name: "a",
                mode: 0o100644,
                data: b"y",
            },
        ]);
        assert_eq!(error(TmpFs::from_cpio(&duplicate)), FsError::Exists);

        let unsupported = cpio::encode(&[cpio::Entry {
            name: "link",
            mode: 0o120777,
            data: b"target",
        }]);
        assert_eq!(error(TmpFs::from_cpio(&unsupported)), FsError::Unsupported);
    }

    #[test]
    fn node_count_tracks_allocations() {
        let fs = TmpFs::new();
        assert_eq!(fs.node_count(), 2); // root is inode 1, next is 2
        fs.create_file("a", b"").expect("file");
        assert_eq!(fs.node_count(), 3);
    }
}
