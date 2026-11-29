//! Kernel glue for the capability-relative VFS.
//!
//! The kernel owns exactly one bootstrap filesystem (the Limine initramfs
//! module) and a global mount table. It does **not** own a global root path:
//! the root node is handed to PID 1 as a directory capability, and children
//! receive their own root capability from their parent.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;

use centaur_abi::Error;
use centaur_block::BlockDevice;
use centaur_cap::Rights;
use centaur_fs::{FileSystem as CentaurFs, FsError as CfsError, Inode as CfsInode};
use centaur_lock::{IrqSpinLock, SpinLock};
use centaur_vfs::tmpfs::TmpFs;
use centaur_vfs::{DirEntry, FileHandle, FileType, FsError, Metadata, MountTable, Node};

/// The bootstrap filesystem root, if the initramfs or CentaurFS mounted.
static ROOT: IrqSpinLock<Option<Arc<dyn Node>>> = IrqSpinLock::new(None);
/// Filesystems mounted below nodes.
static MOUNTS: MountTable = MountTable::new();
/// The CentaurFS instance when the root came from a block device.
static CFS: IrqSpinLock<Option<Arc<CfsFs>>> = IrqSpinLock::new(None);

/// A shared CentaurFS instance mounted from a block device.
pub struct CfsFs {
    state: SpinLock<CfsState>,
}

/// One cached 4 KiB page.
struct CachePage {
    data: Vec<u8>,
    dirty: bool,
}

/// The filesystem plus its write-back page cache.
struct CfsState {
    fs: CentaurFs<&'static dyn BlockDevice>,
    pages: BTreeMap<(u64, u64), CachePage>,
    lru: Vec<(u64, u64)>,
    sizes: BTreeMap<u64, u64>,
}

const PAGE_SIZE: usize = 4096;
const CACHE_PAGES: usize = 64;

impl fmt::Debug for CfsFs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CfsFs")
    }
}

impl CfsState {
    fn touch(&mut self, key: (u64, u64)) {
        if let Some(index) = self.lru.iter().position(|candidate| *candidate == key) {
            self.lru.remove(index);
        }
        self.lru.push(key);
    }

    fn size(&mut self, ino: u64) -> Result<u64, CfsError> {
        if let Some(size) = self.sizes.get(&ino) {
            return Ok(*size);
        }
        let size = self.fs.stat(ino)?.size;
        self.sizes.insert(ino, size);
        Ok(size)
    }

    fn load_page(&mut self, ino: u64, index: u64) -> Result<(), CfsError> {
        let key = (ino, index);
        if self.pages.contains_key(&key) {
            self.touch(key);
            return Ok(());
        }
        if self.pages.len() >= CACHE_PAGES {
            self.evict()?;
        }
        let size = self.size(ino)?;
        let offset = index.saturating_mul(PAGE_SIZE as u64);
        let mut data = alloc::vec![0u8; PAGE_SIZE];
        if offset < size {
            let want = usize::try_from(size - offset)
                .unwrap_or(PAGE_SIZE)
                .min(PAGE_SIZE);
            let read = self.fs.read(ino, offset, &mut data[..want])?;
            if read < want {
                for byte in &mut data[read..want] {
                    *byte = 0;
                }
            }
        }
        self.pages.insert(key, CachePage { data, dirty: false });
        self.lru.push(key);
        Ok(())
    }

    fn evict(&mut self) -> Result<(), CfsError> {
        let key = self.lru.remove(0);
        if let Some(page) = self.pages.remove(&key) {
            if page.dirty {
                self.write_page(key, &page.data)?;
            }
        }
        Ok(())
    }

    fn write_page(&mut self, key: (u64, u64), data: &[u8]) -> Result<(), CfsError> {
        let (ino, index) = key;
        let offset = index.saturating_mul(PAGE_SIZE as u64);
        let size = self.size(ino)?;
        let valid = usize::try_from(size.saturating_sub(offset))
            .unwrap_or(PAGE_SIZE)
            .min(PAGE_SIZE);
        if valid == 0 {
            return Ok(());
        }
        self.fs.write(ino, offset, &data[..valid])?;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), CfsError> {
        let dirty: Vec<(u64, u64)> = self
            .pages
            .iter()
            .filter(|(_, page)| page.dirty)
            .map(|(key, _)| *key)
            .collect();
        for key in dirty {
            if let Some(page) = self.pages.get(&key) {
                let data = page.data.clone();
                self.write_page(key, &data)?;
            }
            if let Some(page) = self.pages.get_mut(&key) {
                page.dirty = false;
            }
        }
        self.fs.fsync()
    }

    fn read_at(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, CfsError> {
        let size = self.size(ino)?;
        if offset >= size {
            return Ok(0);
        }
        let mut done = 0usize;
        while done < buf.len() {
            let absolute = offset.saturating_add(done as u64);
            if absolute >= size {
                break;
            }
            let index = absolute / PAGE_SIZE as u64;
            self.load_page(ino, index)?;
            let key = (ino, index);
            let page = self.pages.get(&key).ok_or(CfsError::Io)?;
            let within = (absolute % PAGE_SIZE as u64) as usize;
            let count = (PAGE_SIZE - within)
                .min(buf.len() - done)
                .min(usize::try_from(size - absolute).unwrap_or(usize::MAX));
            buf[done..done + count].copy_from_slice(&page.data[within..within + count]);
            done += count;
        }
        Ok(done)
    }

    fn write_at(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, CfsError> {
        let mut done = 0usize;
        while done < data.len() {
            let absolute = offset.saturating_add(done as u64);
            let index = absolute / PAGE_SIZE as u64;
            self.load_page(ino, index)?;
            let key = (ino, index);
            let within = (absolute % PAGE_SIZE as u64) as usize;
            let count = (PAGE_SIZE - within).min(data.len() - done);
            let page = self.pages.get_mut(&key).ok_or(CfsError::Io)?;
            page.data[within..within + count].copy_from_slice(&data[done..done + count]);
            page.dirty = true;
            done += count;
        }
        let size = self.size(ino)?;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(CfsError::InvalidArgument)?;
        if end > size {
            self.sizes.insert(ino, end);
        }
        Ok(done)
    }

    fn drop_inode(&mut self, ino: u64) {
        self.pages.retain(|(candidate, _), _| *candidate != ino);
        self.lru.retain(|(candidate, _)| *candidate != ino);
        self.sizes.remove(&ino);
    }
}

impl CfsFs {
    fn new(device: &'static dyn BlockDevice) -> Result<Arc<Self>, CfsError> {
        let fs = CentaurFs::mount(device)?;
        Ok(Arc::new(Self {
            state: SpinLock::new(CfsState {
                fs,
                pages: BTreeMap::new(),
                lru: Vec::new(),
                sizes: BTreeMap::new(),
            }),
        }))
    }

    fn node(self: &Arc<Self>, ino: u64) -> Arc<dyn Node> {
        Arc::new(CfsNode {
            fs: Arc::clone(self),
            ino,
        })
    }

    /// Number of 4 KiB blocks owned by the filesystem.
    fn block_count(&self) -> u64 {
        self.state.lock().fs.block_count()
    }

    fn snapshot_create(&self, name: &str) -> Result<u64, CfsError> {
        let mut state = self.state.lock();
        state.flush()?;
        state.fs.snapshot_create(name)
    }

    fn snapshot_list(&self) -> Vec<centaur_fs::SnapshotInfo> {
        self.state.lock().fs.snapshot_list()
    }

    fn snapshot_rollback(&self, name: &str) -> Result<(), CfsError> {
        let mut state = self.state.lock();
        state.fs.snapshot_rollback(name)?;
        state.pages.clear();
        state.lru.clear();
        state.sizes.clear();
        Ok(())
    }

    fn snapshot_delete(&self, name: &str) -> Result<(), CfsError> {
        let mut state = self.state.lock();
        state.flush()?;
        state.fs.snapshot_delete(name)
    }

    fn flush(&self) -> Result<(), CfsError> {
        self.state.lock().flush()
    }
}

/// A CentaurFS inode exposed through the capability VFS.
#[derive(Debug)]
pub struct CfsNode {
    fs: Arc<CfsFs>,
    ino: u64,
}

impl Node for CfsNode {
    fn lookup(&self, name: &str) -> Result<Arc<dyn Node>, FsError> {
        let mut state = self.fs.state.lock();
        let mut cursor = 0;
        loop {
            match state.fs.readdir(self.ino, cursor).map_err(map_cfs_error)? {
                Some(entry) if entry.name == name => {
                    return Ok(self.fs.node(entry.inode));
                }
                Some(_) => cursor += 1,
                None => return Err(FsError::NotFound),
            }
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        self.fs
            .state
            .lock()
            .read_at(self.ino, offset, buf)
            .map_err(map_cfs_error)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        self.fs
            .state
            .lock()
            .write_at(self.ino, offset, data)
            .map_err(map_cfs_error)
    }

    fn readdir(&self, cursor: u64) -> Result<Option<DirEntry>, FsError> {
        let entry = self
            .fs
            .state
            .lock()
            .fs
            .readdir(self.ino, cursor)
            .map_err(map_cfs_error)?;
        Ok(entry.map(|entry| DirEntry {
            name: entry.name,
            kind: map_cfs_kind(entry.kind),
            ino: entry.inode,
        }))
    }

    fn stat(&self) -> Metadata {
        let mut state = self.fs.state.lock();
        let size = state.size(self.ino).unwrap_or(0);
        match state.fs.stat(self.ino) {
            Ok(mut inode) => {
                inode.size = size;
                metadata(&inode, self.ino)
            }
            Err(_) => Metadata {
                ino: self.ino,
                kind: FileType::File,
                size,
                mode: 0,
            },
        }
    }

    fn create(&self, name: &str, kind: FileType, _mode: u32) -> Result<Arc<dyn Node>, FsError> {
        let ino = self
            .fs
            .state
            .lock()
            .fs
            .create(self.ino, name, map_vfs_kind(kind))
            .map_err(map_cfs_error)?;
        Ok(self.fs.node(ino))
    }

    fn unlink(&self, name: &str) -> Result<(), FsError> {
        let mut state = self.fs.state.lock();
        let mut cursor = 0;
        let mut target = None;
        while let Some(entry) = state.fs.readdir(self.ino, cursor).map_err(map_cfs_error)? {
            if entry.name == name {
                target = Some(entry.inode);
                break;
            }
            cursor += 1;
        }
        state.flush().map_err(map_cfs_error)?;
        state.fs.unlink(self.ino, name).map_err(map_cfs_error)?;
        if let Some(ino) = target {
            state.drop_inode(ino);
        }
        Ok(())
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }
}

fn metadata(inode: &CfsInode, ino: u64) -> Metadata {
    Metadata {
        ino,
        kind: map_cfs_kind(inode.kind),
        size: inode.size,
        mode: inode.mode,
    }
}

fn map_cfs_kind(kind: centaur_fs::FileType) -> FileType {
    match kind {
        centaur_fs::FileType::File => FileType::File,
        centaur_fs::FileType::Directory => FileType::Directory,
    }
}

fn map_vfs_kind(kind: FileType) -> centaur_fs::FileType {
    match kind {
        FileType::File => centaur_fs::FileType::File,
        FileType::Directory => centaur_fs::FileType::Directory,
    }
}

fn map_cfs_error(error: CfsError) -> FsError {
    match error {
        CfsError::NotFound => FsError::NotFound,
        CfsError::Exists => FsError::Exists,
        CfsError::NotDirectory => FsError::NotDirectory,
        CfsError::IsDirectory => FsError::IsDirectory,
        CfsError::NotEmpty => FsError::NotEmpty,
        CfsError::NoSpace => FsError::NoSpace,
        CfsError::Corrupt | CfsError::Io => FsError::Io,
        CfsError::InvalidArgument => FsError::InvalidArgument,
        CfsError::NameTooLong => FsError::NameTooLong,
        CfsError::Unsupported => FsError::Unsupported,
        CfsError::SnapshotLimit => FsError::NoSpace,
    }
}

/// Mount CentaurFS from `device` as the bootstrap root.
pub fn init_from_cfs(device: &'static dyn BlockDevice) -> bool {
    match CfsFs::new(device) {
        Ok(fs) => {
            let blocks = fs.block_count();
            *ROOT.lock() = Some(fs.node(centaur_fs::ROOT_INO));
            *CFS.lock() = Some(fs);
            if crate::crash::configure(device, blocks) {
                crate::kprintln!("QTEST: crash record present");
            }
            crate::kprintln!("QTEST: centaurfs mounted");
            true
        }
        Err(error) => {
            centaur_log::warn!(target: "cfs", "mount failed: {:?}", error);
            false
        }
    }
}

/// Whether the current root is CentaurFS.
pub fn cfs_mounted() -> bool {
    CFS.lock().is_some()
}

/// The CentaurFS instance, if the root came from a block device.
pub fn cfs() -> Option<Arc<CfsFs>> {
    CFS.lock().clone()
}

/// Flush CentaurFS dirty state.
pub fn flush() -> bool {
    match cfs() {
        Some(fs) => fs.flush().is_ok(),
        None => true,
    }
}

extern "C" fn writeback_loop() -> ! {
    loop {
        crate::sched::sleep_ns(1_000_000_000);
        if cfs().is_some() {
            let _ = flush();
        }
    }
}

/// Start the periodic CentaurFS writeback thread.
pub fn start_writeback() -> bool {
    crate::sched::spawn_kernel("cfs-writeback", writeback_loop).is_some()
}

/// Roll the mounted CentaurFS back to `name`.
pub fn rollback_snapshot(name: &str) -> bool {
    match cfs() {
        Some(fs) => fs.snapshot_rollback(name).is_ok(),
        None => false,
    }
}

/// Create a snapshot on the mounted CentaurFS.
pub fn create_snapshot(name: &str) -> Result<u64, FsError> {
    match cfs() {
        Some(fs) => fs.snapshot_create(name).map_err(map_cfs_error),
        None => Err(FsError::Unsupported),
    }
}

/// List CentaurFS snapshots.
pub fn list_snapshots() -> Option<Vec<centaur_fs::SnapshotInfo>> {
    cfs().map(|fs| fs.snapshot_list())
}

/// Delete a CentaurFS snapshot.
pub fn delete_snapshot(name: &str) -> Result<(), FsError> {
    match cfs() {
        Some(fs) => fs.snapshot_delete(name).map_err(map_cfs_error),
        None => Err(FsError::Unsupported),
    }
}

/// Build the bootstrap tmpfs from a cpio `newc` initramfs image.
///
/// Parsing is bounds-checked and rejects unsupported object types. A parse
/// failure leaves the previous root (if any) untouched and returns `false`.
pub fn init_from_cpio(data: &[u8]) -> bool {
    match TmpFs::from_cpio(data) {
        Ok(filesystem) => {
            let root = filesystem.root_arc();
            *ROOT.lock() = Some(root);
            crate::kprintln!("QTEST: initramfs ok");
            true
        }
        Err(error) => {
            centaur_log::warn!(target: "vfs", "initramfs parse failed: {:?}", error);
            false
        }
    }
}

/// The bootstrap root directory, or `None` before the initramfs is mounted.
pub fn root() -> Option<Arc<dyn Node>> {
    ROOT.lock().clone()
}

/// The kernel's global mount table.
pub fn mounts() -> &'static MountTable {
    &MOUNTS
}

/// Build a fully privileged handle for PID 1's root directory.
///
/// The rights include `DUP` and `TRANSFER` so init can hand attenuated roots to
/// its children, and `READ`/`WRITE` so it can read the initramfs and create
/// scratch files.
pub fn root_handle() -> Option<Arc<FileHandle>> {
    root().map(|root| Arc::new(FileHandle::new(root, root_rights())))
}

/// Rights granted to PID 1's bootstrap root capability.
pub fn root_rights() -> Rights {
    Rights::READ | Rights::WRITE | Rights::DUP | Rights::TRANSFER
}

/// Read a whole node into a freshly allocated buffer.
///
/// The node's size is read before allocating; the loop tolerates a concurrent
/// grow by re-checking EOF after each read.
pub fn read_all(node: &Arc<dyn Node>) -> Result<Vec<u8>, FsError> {
    let size = usize::try_from(node.stat().size).map_err(|_| FsError::InvalidArgument)?;
    let mut data = alloc::vec![0u8; size];
    let mut offset = 0usize;
    while offset < data.len() {
        let count = node.read_at(offset as u64, &mut data[offset..])?;
        if count == 0 {
            data.truncate(offset);
            break;
        }
        offset += count;
    }
    Ok(data)
}

/// Map a VFS error to an ABI `errno`.
pub fn map_error(error: FsError) -> Error {
    match error {
        FsError::NotFound => Error::Enoent,
        FsError::NotDirectory => Error::Enotdir,
        FsError::IsDirectory => Error::Eisdir,
        FsError::Exists => Error::Eexist,
        FsError::NotEmpty => Error::Enotempty,
        FsError::Permission => Error::Eperm,
        FsError::ReadOnly => Error::Erofs,
        FsError::InvalidArgument | FsError::Escape => Error::Einval,
        FsError::NameTooLong => Error::Enametoolong,
        FsError::NoSpace => Error::Enospc,
        FsError::Io => Error::Eio,
        FsError::Unsupported => Error::Enotsup,
    }
}

/// Verify that the initramfs root resolves its expected bootstrap files.
///
/// This runs before PID 1 starts and does not create any capability, so it is a
/// pure check of the parsed tree and path resolver.
pub fn self_test() -> bool {
    let Some(root) = root() else {
        return false;
    };
    let handle = FileHandle::new(Arc::clone(&root), root_rights());
    let Ok(init) = handle.open_at("bin/init", 0, Rights::READ, mounts()) else {
        return false;
    };
    let Ok(metadata) = init.stat() else {
        return false;
    };
    if metadata.size == 0 {
        return false;
    }
    let Ok(file) = handle.open_at("etc/hello.txt", 0, Rights::READ, mounts()) else {
        return false;
    };
    let mut buffer = [0u8; 64];
    let Ok(count) = file.read(&mut buffer) else {
        return false;
    };
    if &buffer[..count] != b"hello from userland\n" {
        return false;
    }
    // A hostile path must be rejected, not resolved.
    if handle
        .open_at("../etc/hello.txt", 0, Rights::READ, mounts())
        .is_ok()
    {
        return false;
    }
    crate::kprintln!("QTEST: vfs ok root-resolution=mount-relative");
    true
}
