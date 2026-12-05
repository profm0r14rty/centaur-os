//! Kernel glue for the capability-relative VFS.
//!
//! The kernel owns exactly one bootstrap filesystem (the Limine initramfs
//! module) and a global mount table. It does **not** own a global root path:
//! the root node is handed to PID 1 as a directory capability, and children
//! receive their own root capability from their parent.
//!
//! CentaurFS locking, in order:
//!
//! 1. a per-inode sleeping lock serialises compound operations on one inode;
//! 2. the page cache is sharded and each shard's spinlock protects only the
//!    shard map/LRU, never block I/O;
//! 3. one sleeping filesystem mutex serialises the `&mut` core and the
//!    synchronous block device.
//!
//! No spinlock is held across `read_blocks`/`write_blocks`/`flush`.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use centaur_abi::Error;
use centaur_block::BlockDevice;
use centaur_cap::Rights;
use centaur_fs::{FileSystem as CentaurFs, FsError as CfsError, Inode as CfsInode};
use centaur_lock::{IrqSpinLock, SpinLock};
use centaur_vfs::tmpfs::TmpFs;
use centaur_vfs::{DirEntry, FileHandle, FileType, FsError, Metadata, MountTable, Node};

use crate::sync::Mutex;

/// The bootstrap filesystem root, if the initramfs or CentaurFS mounted.
static ROOT: IrqSpinLock<Option<Arc<dyn Node>>> = IrqSpinLock::new(None);
/// Filesystems mounted below nodes.
static MOUNTS: MountTable = MountTable::new();
/// The CentaurFS instance when the root came from a block device.
static CFS: IrqSpinLock<Option<Arc<CfsFs>>> = IrqSpinLock::new(None);

const PAGE_SIZE: usize = 4096;
const SHARDS: usize = 4;
const PAGES_PER_SHARD: usize = 16;
const WRITEBACK_HIGH_WATER: usize = 32;
const READAHEAD_PAGES: u64 = 8;

/// A shared CentaurFS instance mounted from a block device.
pub struct CfsFs {
    /// Serialises the `&mut` filesystem core and its synchronous device I/O.
    fs: Mutex<FsState>,
    /// Sharded page cache. Each shard's spinlock is held only for map work.
    cache: Vec<SpinLock<PageShard>>,
    /// File sizes including not-yet-written dirty pages.
    sizes: SpinLock<BTreeMap<u64, u64>>,
    /// One sleeping lock per inode, created on first use.
    inode_locks: SpinLock<BTreeMap<u64, Arc<Mutex<()>>>>,
    /// Sequential-read detector per inode.
    readahead: SpinLock<BTreeMap<u64, ReadAhead>>,
}

struct FsState {
    fs: CentaurFs<&'static dyn BlockDevice>,
}

/// One cached 4 KiB page.
struct CachePage {
    data: Vec<u8>,
    dirty: bool,
    /// Incremented on every write so writeback can tell whether the page
    /// changed while its previous contents were being written.
    sequence: u64,
}

/// One page-cache shard.
struct PageShard {
    pages: BTreeMap<(u64, u64), CachePage>,
    lru: Vec<(u64, u64)>,
}

impl PageShard {
    fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
            lru: Vec::new(),
        }
    }

    fn touch(&mut self, key: (u64, u64)) {
        if let Some(index) = self.lru.iter().position(|candidate| *candidate == key) {
            self.lru.remove(index);
        }
        self.lru.push(key);
    }

    fn evict_clean(&mut self) -> bool {
        let candidate = self
            .lru
            .iter()
            .copied()
            .find(|key| self.pages.get(key).is_some_and(|page| !page.dirty));
        if let Some(key) = candidate {
            self.pages.remove(&key);
            self.lru.retain(|candidate| *candidate != key);
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy)]
struct ReadAhead {
    last: u64,
    run: u32,
}

impl fmt::Debug for CfsFs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CfsFs")
    }
}

impl CfsFs {
    fn new(device: &'static dyn BlockDevice) -> Result<Arc<Self>, CfsError> {
        let fs = CentaurFs::mount(device)?;
        let mut cache = Vec::with_capacity(SHARDS);
        for _ in 0..SHARDS {
            cache.push(SpinLock::new(PageShard::new()));
        }
        Ok(Arc::new(Self {
            fs: Mutex::new(FsState { fs }),
            cache,
            sizes: SpinLock::new(BTreeMap::new()),
            inode_locks: SpinLock::new(BTreeMap::new()),
            readahead: SpinLock::new(BTreeMap::new()),
        }))
    }

    fn node(self: &Arc<Self>, ino: u64) -> Arc<dyn Node> {
        Arc::new(CfsNode {
            fs: Arc::clone(self),
            ino,
        })
    }

    fn shard_index(ino: u64, index: u64) -> usize {
        ((ino.wrapping_mul(31).wrapping_add(index.wrapping_mul(17))) as usize) % SHARDS
    }

    fn inode_lock(&self, ino: u64) -> Arc<Mutex<()>> {
        let mut locks = self.inode_locks.lock();
        if let Some(lock) = locks.get(&ino) {
            return Arc::clone(lock);
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(ino, Arc::clone(&lock));
        lock
    }

    fn block_count(&self) -> u64 {
        self.fs.lock().fs.block_count()
    }

    fn size(&self, ino: u64) -> Result<u64, CfsError> {
        {
            let sizes = self.sizes.lock();
            if let Some(size) = sizes.get(&ino) {
                return Ok(*size);
            }
        }
        let size = {
            let mut state = self.fs.lock();
            state.fs.stat(ino)?.size
        };
        self.sizes.lock().insert(ino, size);
        Ok(size)
    }

    fn note_size(&self, ino: u64, size: u64) {
        let mut sizes = self.sizes.lock();
        let current = sizes.get(&ino).copied().unwrap_or(0);
        if size > current {
            sizes.insert(ino, size);
        }
    }

    fn cached_page(&self, ino: u64, index: u64) -> Option<Vec<u8>> {
        let shard = &self.cache[Self::shard_index(ino, index)];
        let mut shard = shard.lock();
        let key = (ino, index);
        let data = shard.pages.get(&key).map(|page| page.data.clone())?;
        shard.touch(key);
        Some(data)
    }

    fn page_is_cached(&self, ino: u64, index: u64) -> bool {
        let shard = &self.cache[Self::shard_index(ino, index)];
        let shard = shard.lock();
        shard.pages.contains_key(&(ino, index))
    }

    /// Read one page through the filesystem mutex. No shard lock is held.
    fn read_page(&self, ino: u64, index: u64) -> Result<Vec<u8>, CfsError> {
        let size = self.size(ino)?;
        let offset = index.saturating_mul(PAGE_SIZE as u64);
        let mut data = vec![0u8; PAGE_SIZE];
        if offset < size {
            let want = usize::try_from(size - offset)
                .unwrap_or(PAGE_SIZE)
                .min(PAGE_SIZE);
            let mut state = self.fs.lock();
            let read = state.fs.read(ino, offset, &mut data[..want])?;
            for byte in &mut data[read..want] {
                *byte = 0;
            }
        }
        Ok(data)
    }

    /// Try to install a page in its shard. Returns false when the shard is
    /// full of dirty pages; the caller then serves the operation uncached.
    fn try_install(&self, ino: u64, index: u64, data: Vec<u8>) -> bool {
        let shard = &self.cache[Self::shard_index(ino, index)];
        let mut shard = shard.lock();
        let key = (ino, index);
        if shard.pages.contains_key(&key) {
            shard.touch(key);
            return true;
        }
        if shard.pages.len() >= PAGES_PER_SHARD && !shard.evict_clean() {
            return false;
        }
        shard.pages.insert(
            key,
            CachePage {
                data,
                dirty: false,
                sequence: 0,
            },
        );
        shard.lru.push(key);
        true
    }

    fn install_clean(&self, ino: u64, index: u64, data: Vec<u8>) {
        let _ = self.try_install(ino, index, data);
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, CfsError> {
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
            let within = (absolute % PAGE_SIZE as u64) as usize;
            let count = (PAGE_SIZE - within)
                .min(buf.len() - done)
                .min(usize::try_from(size - absolute).unwrap_or(usize::MAX));
            let page = match self.cached_page(ino, index) {
                Some(page) => page,
                None => {
                    let data = self.read_page(ino, index)?;
                    self.install_clean(ino, index, data.clone());
                    data
                }
            };
            buf[done..done + count].copy_from_slice(&page[within..within + count]);
            done += count;
            self.note_read(ino, index)?;
        }
        Ok(done)
    }

    fn readahead_after(&self, ino: u64, index: u64) -> Result<(), CfsError> {
        for ahead in 1..=READAHEAD_PAGES {
            let next = index.saturating_add(ahead);
            if self.page_is_cached(ino, next) {
                continue;
            }
            let data = self.read_page(ino, next)?;
            self.install_clean(ino, next, data);
        }
        Ok(())
    }

    fn note_read(&self, ino: u64, index: u64) -> Result<(), CfsError> {
        let trigger = {
            let mut readahead = self.readahead.lock();
            let entry = readahead.entry(ino).or_insert(ReadAhead {
                last: u64::MAX,
                run: 0,
            });
            if entry.last == index.saturating_sub(1) {
                entry.run = entry.run.saturating_add(1);
            } else {
                entry.run = 1;
            }
            entry.last = index;
            entry.run >= 2
        };
        if trigger {
            self.readahead_after(ino, index)?;
        }
        Ok(())
    }

    /// Write into a cached page. Returns false if the shard cannot hold it and
    /// the caller must fall back to a direct filesystem write.
    fn write_cached(
        &self,
        ino: u64,
        index: u64,
        within: usize,
        data: &[u8],
    ) -> Result<bool, CfsError> {
        let shard = &self.cache[Self::shard_index(ino, index)];
        let mut shard = shard.lock();
        let key = (ino, index);
        if let Some(page) = shard.pages.get_mut(&key) {
            page.data[within..within + data.len()].copy_from_slice(data);
            page.dirty = true;
            page.sequence = page.sequence.saturating_add(1);
            shard.touch(key);
            return Ok(true);
        }
        if shard.pages.len() >= PAGES_PER_SHARD && !shard.evict_clean() {
            return Ok(false);
        }
        drop(shard);
        // A partial page needs its existing bytes; read them without any shard
        // lock held.
        let mut page = vec![0u8; PAGE_SIZE];
        let disk_size = {
            let mut state = self.fs.lock();
            state.fs.stat(ino)?.size
        };
        let offset = index.saturating_mul(PAGE_SIZE as u64);
        if offset < disk_size {
            let want = usize::try_from(disk_size - offset)
                .unwrap_or(PAGE_SIZE)
                .min(PAGE_SIZE);
            let mut state = self.fs.lock();
            let read = state.fs.read(ino, offset, &mut page[..want])?;
            for byte in &mut page[read..want] {
                *byte = 0;
            }
        }
        page[within..within + data.len()].copy_from_slice(data);
        let shard = &self.cache[Self::shard_index(ino, index)];
        let mut shard = shard.lock();
        if let Some(existing) = shard.pages.get_mut(&key) {
            existing.data[within..within + data.len()].copy_from_slice(data);
            existing.dirty = true;
            existing.sequence = existing.sequence.saturating_add(1);
        } else {
            if shard.pages.len() >= PAGES_PER_SHARD && !shard.evict_clean() {
                return Ok(false);
            }
            shard.pages.insert(
                key,
                CachePage {
                    data: page,
                    dirty: true,
                    sequence: 1,
                },
            );
        }
        shard.touch(key);
        Ok(true)
    }

    fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, CfsError> {
        if data.is_empty() {
            return Ok(0);
        }
        let mut done = 0usize;
        while done < data.len() {
            let absolute = offset.saturating_add(done as u64);
            let index = absolute / PAGE_SIZE as u64;
            let within = (absolute % PAGE_SIZE as u64) as usize;
            let count = (PAGE_SIZE - within).min(data.len() - done);
            let chunk = &data[done..done + count];
            if !self.write_cached(ino, index, within, chunk)? {
                // Shard full of dirty pages: write through the filesystem so
                // the operation still succeeds. This is the slow path.
                let mut page = vec![0u8; PAGE_SIZE];
                let disk_size = {
                    let mut state = self.fs.lock();
                    state.fs.stat(ino)?.size
                };
                let page_offset = index.saturating_mul(PAGE_SIZE as u64);
                if page_offset < disk_size {
                    let want = usize::try_from(disk_size - page_offset)
                        .unwrap_or(PAGE_SIZE)
                        .min(PAGE_SIZE);
                    let mut state = self.fs.lock();
                    let read = state.fs.read(ino, page_offset, &mut page[..want])?;
                    for byte in &mut page[read..want] {
                        *byte = 0;
                    }
                }
                page[within..within + count].copy_from_slice(chunk);
                let mut state = self.fs.lock();
                state.fs.write(ino, page_offset, &page)?;
            }
            done += count;
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(CfsError::InvalidArgument)?;
        self.note_size(ino, end);
        Ok(done)
    }

    /// Write every dirty page and commit the filesystem.
    fn flush(&self) -> Result<(), CfsError> {
        let sizes: BTreeMap<u64, u64> = self.sizes.lock().clone();
        let mut dirty: Vec<((u64, u64), Vec<u8>, u64)> = Vec::new();
        for shard in &self.cache {
            let mut shard = shard.lock();
            for (key, page) in shard.pages.iter_mut() {
                if page.dirty {
                    dirty.push((*key, page.data.clone(), page.sequence));
                    page.dirty = false;
                }
            }
        }
        let mut state = self.fs.lock();
        state.fs.begin();
        let mut failure = None;
        for ((ino, index), data, sequence) in dirty {
            let size = sizes
                .get(&ino)
                .copied()
                .or_else(|| state.fs.stat(ino).ok().map(|inode| inode.size))
                .unwrap_or(0);
            let offset = index.saturating_mul(PAGE_SIZE as u64);
            let valid = usize::try_from(size.saturating_sub(offset))
                .unwrap_or(PAGE_SIZE)
                .min(PAGE_SIZE);
            let mut written = true;
            if valid > 0 {
                if let Err(error) = state.fs.write(ino, offset, &data[..valid]) {
                    failure = Some(error);
                    written = false;
                }
            }
            let shard = &self.cache[Self::shard_index(ino, index)];
            let mut shard = shard.lock();
            if let Some(page) = shard.pages.get_mut(&(ino, index)) {
                page.dirty = !written || page.sequence != sequence;
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        state.fs.fsync()
    }

    fn dirty_pages(&self) -> usize {
        let mut dirty = 0usize;
        for shard in &self.cache {
            let shard = shard.lock();
            dirty += shard.pages.values().filter(|page| page.dirty).count();
        }
        dirty
    }

    fn drop_inode(&self, ino: u64) {
        for shard in &self.cache {
            let mut shard = shard.lock();
            shard.pages.retain(|(candidate, _), _| *candidate != ino);
            shard.lru.retain(|(candidate, _)| *candidate != ino);
        }
        self.sizes.lock().remove(&ino);
        self.readahead.lock().remove(&ino);
        self.inode_locks.lock().remove(&ino);
    }

    fn clear_cache(&self) {
        for shard in &self.cache {
            let mut shard = shard.lock();
            shard.pages.clear();
            shard.lru.clear();
        }
        self.sizes.lock().clear();
        self.readahead.lock().clear();
    }

    fn snapshot_create(&self, name: &str) -> Result<u64, CfsError> {
        self.flush()?;
        let mut state = self.fs.lock();
        state.fs.snapshot_create(name)
    }

    fn snapshot_list(&self) -> Vec<centaur_fs::SnapshotInfo> {
        self.fs.lock().fs.snapshot_list()
    }

    fn snapshot_rollback(&self, name: &str) -> Result<(), CfsError> {
        self.flush()?;
        let mut state = self.fs.lock();
        state.fs.snapshot_rollback(name)?;
        drop(state);
        self.clear_cache();
        Ok(())
    }

    fn snapshot_delete(&self, name: &str) -> Result<(), CfsError> {
        self.flush()?;
        let mut state = self.fs.lock();
        state.fs.snapshot_delete(name)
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
        let lock = self.fs.inode_lock(self.ino);
        let _guard = lock.lock();
        let mut state = self.fs.fs.lock();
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
        let lock = self.fs.inode_lock(self.ino);
        let _guard = lock.lock();
        self.fs
            .read_at(self.ino, offset, buf)
            .map_err(map_cfs_error)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        let lock = self.fs.inode_lock(self.ino);
        let _guard = lock.lock();
        self.fs
            .write_at(self.ino, offset, data)
            .map_err(map_cfs_error)
    }

    fn readdir(&self, cursor: u64) -> Result<Option<DirEntry>, FsError> {
        let lock = self.fs.inode_lock(self.ino);
        let _guard = lock.lock();
        let entry = self
            .fs
            .fs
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
        let size = self.fs.size(self.ino).unwrap_or(0);
        let inode = {
            let mut state = self.fs.fs.lock();
            state.fs.stat(self.ino)
        };
        match inode {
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
        let lock = self.fs.inode_lock(self.ino);
        let _guard = lock.lock();
        let ino = {
            let mut state = self.fs.fs.lock();
            state
                .fs
                .create(self.ino, name, map_vfs_kind(kind))
                .map_err(map_cfs_error)?
        };
        self.fs.note_size(ino, 0);
        Ok(self.fs.node(ino))
    }

    fn unlink(&self, name: &str) -> Result<(), FsError> {
        let lock = self.fs.inode_lock(self.ino);
        let _guard = lock.lock();
        let mut state = self.fs.fs.lock();
        let mut cursor = 0;
        let mut target = None;
        while let Some(entry) = state.fs.readdir(self.ino, cursor).map_err(map_cfs_error)? {
            if entry.name == name {
                target = Some(entry.inode);
                break;
            }
            cursor += 1;
        }
        drop(state);
        self.fs.flush().map_err(map_cfs_error)?;
        {
            let mut state = self.fs.fs.lock();
            state.fs.unlink(self.ino, name).map_err(map_cfs_error)?;
        }
        if let Some(ino) = target {
            self.fs.drop_inode(ino);
        }
        Ok(())
    }

    fn rename(&self, from: &str, to_dir: &Arc<dyn Node>, to: &str) -> Result<(), FsError> {
        let Some(target) = to_dir
            .as_any()
            .and_then(|any| any.downcast_ref::<CfsNode>())
        else {
            return Err(FsError::Unsupported);
        };
        if !Arc::ptr_eq(&self.fs, &target.fs) {
            return Err(FsError::Unsupported);
        }
        self.fs.flush().map_err(map_cfs_error)?;
        let first_ino = self.ino.min(target.ino);
        let second_ino = self.ino.max(target.ino);
        let first = self.fs.inode_lock(first_ino);
        let _first_guard = first.lock();
        let second = if second_ino != first_ino {
            Some(self.fs.inode_lock(second_ino))
        } else {
            None
        };
        let _second_guard = second.as_ref().map(|lock| lock.lock());
        let mut state = self.fs.fs.lock();
        state
            .fs
            .rename(self.ino, from, target.ino, to)
            .map_err(map_cfs_error)
    }

    fn link(&self, from: &str, to_dir: &Arc<dyn Node>, to: &str) -> Result<(), FsError> {
        let Some(target) = to_dir
            .as_any()
            .and_then(|any| any.downcast_ref::<CfsNode>())
        else {
            return Err(FsError::Unsupported);
        };
        if !Arc::ptr_eq(&self.fs, &target.fs) {
            return Err(FsError::Unsupported);
        }
        self.fs.flush().map_err(map_cfs_error)?;
        let first_ino = self.ino.min(target.ino);
        let second_ino = self.ino.max(target.ino);
        let first = self.fs.inode_lock(first_ino);
        let _first_guard = first.lock();
        let second = if second_ino != first_ino {
            Some(self.fs.inode_lock(second_ino))
        } else {
            None
        };
        let _second_guard = second.as_ref().map(|lock| lock.lock());
        let mut state = self.fs.fs.lock();
        state
            .fs
            .link(self.ino, from, target.ino, to)
            .map_err(map_cfs_error)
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
                crate::kqtest!("QTEST: crash record present");
            }
            crate::kqtest!("QTEST: centaurfs mounted");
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
        if let Some(fs) = cfs() {
            // Throttle: a large dirty set is written in bounded bursts with a
            // sleep between them so a writer cannot monopolise the device.
            while fs.dirty_pages() > WRITEBACK_HIGH_WATER {
                if fs.flush().is_err() {
                    break;
                }
                crate::sched::sleep_ns(50_000_000);
            }
            let _ = fs.flush();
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
            crate::kqtest!("QTEST: initramfs ok");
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
        FsError::Permission => Error::Ecapdenied,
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
#[cfg(feature = "selftest")]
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
    crate::kqtest!("QTEST: vfs ok root-resolution=mount-relative");
    true
}
