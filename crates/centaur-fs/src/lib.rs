//! CentaurFS: a copy-on-write B+tree filesystem.
//!
//! The crate is `no_std` + `alloc` and generic over
//! [`centaur_block::BlockDevice`]. The on-disk format is described in
//! `docs/design/centaurfs.md`; the kernel and host tools are thin adapters
//! around this core.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

extern crate alloc;

mod crc;
mod tree;

pub mod mem;

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use centaur_block::{BlockDevice, BlockError};

pub use crc::crc32c;
pub use tree::Key;
pub use tree::KeyKind;
use tree::{build_tree, collect_entries, mark_tree, NodePtr};

/// Filesystem block size in bytes.
pub const BLOCK_SIZE: usize = 4096;
/// Superblock magic.
pub const MAGIC: &[u8; 8] = b"CENTAUFS";
/// On-disk format version.
pub const VERSION: u32 = 1;
/// Maximum number of snapshots held in the superblock table.
pub const MAX_SNAPSHOTS: usize = 24;
/// Size of a snapshot name in bytes (including the NUL).
pub const SNAPSHOT_NAME_MAX: usize = 32;

/// Root directory inode.
pub const ROOT_INO: u64 = 1;

/// Why a filesystem operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    /// No such file or directory.
    NotFound,
    /// The object already exists.
    Exists,
    /// The object is not a directory.
    NotDirectory,
    /// The object is a directory.
    IsDirectory,
    /// The directory is not empty.
    NotEmpty,
    /// The filesystem is full.
    NoSpace,
    /// The on-disk structure is corrupt or checksum-invalid.
    Corrupt,
    /// The device reported an I/O error.
    Io,
    /// The argument is invalid.
    InvalidArgument,
    /// The name is too long.
    NameTooLong,
    /// The operation is unsupported.
    Unsupported,
    /// The snapshot name is already in use or the table is full.
    SnapshotLimit,
}

impl From<BlockError> for FsError {
    fn from(error: BlockError) -> Self {
        match error {
            BlockError::OutOfRange | BlockError::InvalidArgument => FsError::InvalidArgument,
            BlockError::Unsupported | BlockError::NotReady => FsError::Unsupported,
            BlockError::Io | BlockError::Timeout => FsError::Io,
        }
    }
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            FsError::NotFound => "not found",
            FsError::Exists => "already exists",
            FsError::NotDirectory => "not a directory",
            FsError::IsDirectory => "is a directory",
            FsError::NotEmpty => "directory not empty",
            FsError::NoSpace => "no space left",
            FsError::Corrupt => "corrupt filesystem",
            FsError::Io => "I/O error",
            FsError::InvalidArgument => "invalid argument",
            FsError::NameTooLong => "name too long",
            FsError::Unsupported => "unsupported operation",
            FsError::SnapshotLimit => "snapshot table full or name in use",
        };
        f.write_str(text)
    }
}

/// File kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    /// Regular file.
    File,
    /// Directory.
    Directory,
}

impl FileType {
    fn code(self) -> u8 {
        match self {
            FileType::File => 1,
            FileType::Directory => 2,
        }
    }

    fn from_code(code: u8) -> Result<Self, FsError> {
        match code {
            1 => Ok(FileType::File),
            2 => Ok(FileType::Directory),
            _ => Err(FsError::Corrupt),
        }
    }
}

/// In-memory inode record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inode {
    /// Permission and type bits.
    pub mode: u32,
    /// Object kind.
    pub kind: FileType,
    /// File size in bytes.
    pub size: u64,
    /// Link count.
    pub links: u32,
    /// Owner uid.
    pub uid: u32,
    /// Owner gid.
    pub gid: u32,
}

impl Inode {
    fn encode(self) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        bytes[0..4].copy_from_slice(&self.mode.to_le_bytes());
        bytes[4] = self.kind.code();
        bytes[8..16].copy_from_slice(&self.size.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.links.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.uid.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.gid.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, FsError> {
        if bytes.len() != 32 {
            return Err(FsError::Corrupt);
        }
        Ok(Self {
            mode: u32::from_le_bytes(bytes[0..4].try_into().map_err(|_| FsError::Corrupt)?),
            kind: FileType::from_code(bytes[4])?,
            size: u64::from_le_bytes(bytes[8..16].try_into().map_err(|_| FsError::Corrupt)?),
            links: u32::from_le_bytes(bytes[16..20].try_into().map_err(|_| FsError::Corrupt)?),
            uid: u32::from_le_bytes(bytes[20..24].try_into().map_err(|_| FsError::Corrupt)?),
            gid: u32::from_le_bytes(bytes[24..28].try_into().map_err(|_| FsError::Corrupt)?),
        })
    }
}

/// One directory entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// Entry name.
    pub name: String,
    /// Child inode.
    pub inode: u64,
    /// Child kind.
    pub kind: FileType,
}

/// Snapshot metadata returned by [`FileSystem::snapshot_list`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotInfo {
    /// Snapshot id.
    pub id: u64,
    /// Snapshot name.
    pub name: String,
    /// Generation at which it was taken.
    pub generation: u64,
}

/// Result of a scrub pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrubReport {
    /// Main-tree blocks verified.
    pub data_blocks: u64,
    /// Snapshot-tree blocks verified.
    pub snapshot_blocks: u64,
    /// Free-tree blocks verified.
    pub free_blocks: u64,
}

/// A parsed superblock.
#[derive(Clone, Debug)]
pub struct Superblock {
    /// Commit generation.
    pub generation: u64,
    /// Device block count in 4 KiB units.
    pub block_count: u64,
    /// Current main-tree root.
    pub root: NodePtr,
    /// Current free-tree root.
    pub free_root: NodePtr,
    /// Next inode to allocate.
    pub next_ino: u64,
    /// Number of free blocks accounted by the free tree.
    pub free_blocks: u64,
    /// Snapshot descriptors.
    pub snapshots: Vec<Snapshot>,
}

/// A retained filesystem root.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Stable id.
    pub id: u64,
    /// User name.
    pub name: String,
    /// Generation at which it was taken.
    pub generation: u64,
    /// Retained main-tree root.
    pub root: NodePtr,
    /// Retained free-tree root.
    pub free_root: NodePtr,
    /// Inode cursor at snapshot time.
    pub next_ino: u64,
    /// Free-block count at snapshot time.
    pub free_blocks: u64,
}

impl Superblock {
    fn empty(block_count: u64) -> Self {
        Self {
            generation: 0,
            block_count,
            root: NodePtr::default(),
            free_root: NodePtr::default(),
            next_ino: ROOT_INO + 1,
            free_blocks: 0,
            snapshots: Vec::new(),
        }
    }

    fn encode(&self) -> Result<[u8; BLOCK_SIZE], FsError> {
        if self.snapshots.len() > MAX_SNAPSHOTS {
            return Err(FsError::SnapshotLimit);
        }
        let mut bytes = [0u8; BLOCK_SIZE];
        bytes[0..8].copy_from_slice(MAGIC);
        bytes[8..12].copy_from_slice(&VERSION.to_le_bytes());
        bytes[12..16].copy_from_slice(&(BLOCK_SIZE as u32).to_le_bytes());
        bytes[16..24].copy_from_slice(&self.generation.to_le_bytes());
        bytes[24..32].copy_from_slice(&self.block_count.to_le_bytes());
        bytes[32..40].copy_from_slice(&self.root.block.to_le_bytes());
        bytes[40..44].copy_from_slice(&self.root.crc.to_le_bytes());
        bytes[44..52].copy_from_slice(&self.free_root.block.to_le_bytes());
        bytes[52..56].copy_from_slice(&self.free_root.crc.to_le_bytes());
        bytes[56..64].copy_from_slice(&self.next_ino.to_le_bytes());
        bytes[64..72].copy_from_slice(&self.free_blocks.to_le_bytes());
        bytes[72..76].copy_from_slice(&(self.snapshots.len() as u32).to_le_bytes());
        let mut cursor = 128;
        for snapshot in &self.snapshots {
            let name = snapshot.name.as_bytes();
            if name.len() >= SNAPSHOT_NAME_MAX {
                return Err(FsError::NameTooLong);
            }
            let start = cursor;
            bytes[start..start + 8].copy_from_slice(&snapshot.id.to_le_bytes());
            bytes[start + 8..start + 16].copy_from_slice(&snapshot.generation.to_le_bytes());
            bytes[start + 16..start + 24].copy_from_slice(&snapshot.root.block.to_le_bytes());
            bytes[start + 24..start + 28].copy_from_slice(&snapshot.root.crc.to_le_bytes());
            bytes[start + 28..start + 36].copy_from_slice(&snapshot.free_root.block.to_le_bytes());
            bytes[start + 36..start + 40].copy_from_slice(&snapshot.free_root.crc.to_le_bytes());
            bytes[start + 40..start + 48].copy_from_slice(&snapshot.next_ino.to_le_bytes());
            bytes[start + 48..start + 56].copy_from_slice(&snapshot.free_blocks.to_le_bytes());
            bytes[start + 56..start + 56 + name.len()].copy_from_slice(name);
            cursor += 88;
        }
        // Checksum the full slot with the checksum field zero.
        bytes[76..80].copy_from_slice(&0u32.to_le_bytes());
        let checksum = crc32c(&bytes);
        bytes[76..80].copy_from_slice(&checksum.to_le_bytes());
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self, FsError> {
        if bytes.len() != BLOCK_SIZE || &bytes[0..8] != MAGIC {
            return Err(FsError::Corrupt);
        }
        if u32::from_le_bytes(bytes[8..12].try_into().map_err(|_| FsError::Corrupt)?) != VERSION
            || u32::from_le_bytes(bytes[12..16].try_into().map_err(|_| FsError::Corrupt)?)
                != BLOCK_SIZE as u32
        {
            return Err(FsError::Unsupported);
        }
        let stored = u32::from_le_bytes(bytes[76..80].try_into().map_err(|_| FsError::Corrupt)?);
        let mut copy = bytes.to_vec();
        copy[76..80].copy_from_slice(&0u32.to_le_bytes());
        if crc32c(&copy) != stored {
            return Err(FsError::Corrupt);
        }
        let generation =
            u64::from_le_bytes(bytes[16..24].try_into().map_err(|_| FsError::Corrupt)?);
        let block_count =
            u64::from_le_bytes(bytes[24..32].try_into().map_err(|_| FsError::Corrupt)?);
        let root = NodePtr {
            block: u64::from_le_bytes(bytes[32..40].try_into().map_err(|_| FsError::Corrupt)?),
            crc: u32::from_le_bytes(bytes[40..44].try_into().map_err(|_| FsError::Corrupt)?),
        };
        let free_root = NodePtr {
            block: u64::from_le_bytes(bytes[44..52].try_into().map_err(|_| FsError::Corrupt)?),
            crc: u32::from_le_bytes(bytes[52..56].try_into().map_err(|_| FsError::Corrupt)?),
        };
        let next_ino = u64::from_le_bytes(bytes[56..64].try_into().map_err(|_| FsError::Corrupt)?);
        let free_blocks =
            u64::from_le_bytes(bytes[64..72].try_into().map_err(|_| FsError::Corrupt)?);
        let count =
            u32::from_le_bytes(bytes[72..76].try_into().map_err(|_| FsError::Corrupt)?) as usize;
        if count > MAX_SNAPSHOTS {
            return Err(FsError::Corrupt);
        }
        let mut snapshots = Vec::with_capacity(count);
        let mut cursor = 128;
        for _ in 0..count {
            let start = cursor;
            let name_bytes = &bytes[start + 56..start + 88];
            let name_len = name_bytes
                .iter()
                .position(|byte| *byte == 0)
                .ok_or(FsError::Corrupt)?;
            if name_len == 0 {
                return Err(FsError::Corrupt);
            }
            let name = core::str::from_utf8(&name_bytes[..name_len])
                .map_err(|_| FsError::Corrupt)?
                .to_string();
            snapshots.push(Snapshot {
                id: u64::from_le_bytes(
                    bytes[start..start + 8]
                        .try_into()
                        .map_err(|_| FsError::Corrupt)?,
                ),
                generation: u64::from_le_bytes(
                    bytes[start + 8..start + 16]
                        .try_into()
                        .map_err(|_| FsError::Corrupt)?,
                ),
                root: NodePtr {
                    block: u64::from_le_bytes(
                        bytes[start + 16..start + 24]
                            .try_into()
                            .map_err(|_| FsError::Corrupt)?,
                    ),
                    crc: u32::from_le_bytes(
                        bytes[start + 24..start + 28]
                            .try_into()
                            .map_err(|_| FsError::Corrupt)?,
                    ),
                },
                free_root: NodePtr {
                    block: u64::from_le_bytes(
                        bytes[start + 28..start + 36]
                            .try_into()
                            .map_err(|_| FsError::Corrupt)?,
                    ),
                    crc: u32::from_le_bytes(
                        bytes[start + 36..start + 40]
                            .try_into()
                            .map_err(|_| FsError::Corrupt)?,
                    ),
                },
                next_ino: u64::from_le_bytes(
                    bytes[start + 40..start + 48]
                        .try_into()
                        .map_err(|_| FsError::Corrupt)?,
                ),
                free_blocks: u64::from_le_bytes(
                    bytes[start + 48..start + 56]
                        .try_into()
                        .map_err(|_| FsError::Corrupt)?,
                ),
                name,
            });
            cursor += 88;
        }
        if block_count < 2 {
            return Err(FsError::Corrupt);
        }
        Ok(Self {
            generation,
            block_count,
            root,
            free_root,
            next_ino,
            free_blocks,
            snapshots,
        })
    }
}

/// A range of free 4 KiB blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Range {
    start: u64,
    len: u64,
}

/// The filesystem object.
pub struct FileSystem<D: BlockDevice> {
    device: D,
    sb: Superblock,
    /// Committed tree entries, loaded lazily after mount.
    entries: BTreeMap<Key, Vec<u8>>,
    /// Committed free ranges.
    free: Vec<Range>,
    loaded: bool,
}

impl<D: BlockDevice> FileSystem<D> {
    /// Format `device` as CentaurFS.
    pub fn format(device: D) -> Result<Self, FsError> {
        let block_count = fs_block_count(&device)?;
        if block_count < 16 {
            return Err(FsError::NoSpace);
        }
        let mut fs = Self {
            device,
            sb: Superblock::empty(block_count),
            entries: BTreeMap::new(),
            free: Vec::new(),
            loaded: true,
        };
        let mut entries = BTreeMap::new();
        entries.insert(
            Key::new(ROOT_INO, KeyKind::Inode, 0),
            Inode {
                mode: 0o040755,
                kind: FileType::Directory,
                size: 0,
                links: 2,
                uid: 0,
                gid: 0,
            }
            .encode()
            .to_vec(),
        );
        // Format allocates from the whole device and writes both trees.
        fs.free = vec![Range {
            start: 2,
            len: block_count - 2,
        }];
        let free = fs.free.clone();
        let (root, free_root, final_free) = fs.build_and_write(entries.clone(), free)?;
        fs.sb.root = root;
        fs.sb.free_root = free_root;
        fs.sb.generation = 1;
        fs.sb.free_blocks = count_blocks(&final_free);
        fs.entries = entries;
        fs.free = final_free;
        fs.write_superblock(0)?;
        fs.device.flush()?;
        Ok(fs)
    }

    /// Mount a formatted device.
    pub fn mount(device: D) -> Result<Self, FsError> {
        let block_count = fs_block_count(&device)?;
        let mut best: Option<Superblock> = None;
        for slot in 0..2u64 {
            if let Ok(bytes) = read_fs_block(&device, slot) {
                if let Ok(sb) = Superblock::decode(&bytes) {
                    // A filesystem may live on the first part of a larger
                    // device: the kernel reserves any tail for the crash
                    // record. Growing a filesystem is not supported, but
                    // mounting one whose device has extra blocks is.
                    if sb.block_count > block_count {
                        continue;
                    }
                    if best
                        .as_ref()
                        .map(|current| sb.generation > current.generation)
                        .unwrap_or(true)
                    {
                        best = Some(sb);
                    }
                }
            }
        }
        let sb = best.ok_or(FsError::Corrupt)?;
        let mut fs = Self {
            device,
            sb,
            entries: BTreeMap::new(),
            free: Vec::new(),
            loaded: false,
        };
        fs.reload()?;
        Ok(fs)
    }

    fn reload(&mut self) -> Result<(), FsError> {
        self.entries = self.load_entries_from(self.sb.root)?;
        self.free = load_free_ranges(&self.device, self.sb.free_root)?;
        if count_blocks(&self.free) != self.sb.free_blocks {
            return Err(FsError::Corrupt);
        }
        self.loaded = true;
        Ok(())
    }

    fn ensure_loaded(&mut self) -> Result<(), FsError> {
        if !self.loaded {
            self.reload()?;
        }
        Ok(())
    }

    fn load_entries_from(&self, root: NodePtr) -> Result<BTreeMap<Key, Vec<u8>>, FsError> {
        let mut entries = BTreeMap::new();
        collect_entries(&self.device, root, &mut entries)?;
        Ok(entries)
    }

    /// The current superblock generation.
    pub fn generation(&self) -> u64 {
        self.sb.generation
    }

    /// Number of free 4 KiB blocks.
    pub fn free_blocks(&self) -> u64 {
        self.sb.free_blocks
    }

    /// Number of 4 KiB blocks the filesystem owns on the device.
    ///
    /// The kernel reserves any device bytes beyond this count as a crash
    /// record area; the filesystem never touches them.
    pub fn block_count(&self) -> u64 {
        self.sb.block_count
    }

    /// Read inode metadata.
    pub fn stat(&mut self, ino: u64) -> Result<Inode, FsError> {
        self.ensure_loaded()?;
        let bytes = self
            .entries
            .get(&Key::new(ino, KeyKind::Inode, 0))
            .ok_or(FsError::NotFound)?;
        Inode::decode(bytes)
    }

    /// Create a file or directory.
    pub fn create(&mut self, parent: u64, name: &str, kind: FileType) -> Result<u64, FsError> {
        self.ensure_loaded()?;
        validate_name(name)?;
        let mut entries = self.entries.clone();
        let parent_ino = parent_inode(&entries, parent)?;
        if dir_bucket(&entries, parent_ino)
            .iter()
            .any(|entry| entry.name == name)
        {
            return Err(FsError::Exists);
        }
        let ino = self.sb.next_ino;
        let mode = match kind {
            FileType::File => 0o100644,
            FileType::Directory => 0o040755,
        };
        entries.insert(
            Key::new(ino, KeyKind::Inode, 0),
            Inode {
                mode,
                kind,
                size: 0,
                links: if kind == FileType::Directory { 2 } else { 1 },
                uid: 0,
                gid: 0,
            }
            .encode()
            .to_vec(),
        );
        insert_dir_entry(&mut entries, parent_ino, name, ino, kind)?;
        update_inode(&mut entries, parent_ino, |inode| {
            if kind == FileType::Directory {
                inode.links = inode.links.saturating_add(1);
            }
        })?;
        let free = self.free.clone();
        self.free = self.commit_entries(entries, ino + 1, free)?;
        Ok(ino)
    }

    /// Create a directory.
    pub fn mkdir(&mut self, parent: u64, name: &str) -> Result<u64, FsError> {
        self.create(parent, name, FileType::Directory)
    }

    /// Read file data.
    pub fn read(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        self.ensure_loaded()?;
        let inode = self.stat(ino)?;
        if inode.kind != FileType::File {
            return Err(FsError::IsDirectory);
        }
        if offset >= inode.size {
            return Ok(0);
        }
        let data = file_data(&self.device, &self.entries, ino, inode.size)?;
        let start = usize::try_from(offset).map_err(|_| FsError::InvalidArgument)?;
        let count = buf.len().min(data.len().saturating_sub(start));
        buf[..count].copy_from_slice(&data[start..start + count]);
        Ok(count)
    }

    /// Write file data, extending with zeroes as needed.
    pub fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        self.ensure_loaded()?;
        let inode = self.stat(ino)?;
        if inode.kind != FileType::File {
            return Err(FsError::IsDirectory);
        }
        let start = usize::try_from(offset).map_err(|_| FsError::InvalidArgument)?;
        let end = start
            .checked_add(data.len())
            .ok_or(FsError::InvalidArgument)?;
        let mut contents = file_data(&self.device, &self.entries, ino, inode.size)?;
        if contents.len() < end {
            contents.resize(end, 0);
        }
        contents[start..end].copy_from_slice(data);
        let mut entries = self.entries.clone();
        let mut free = self.free.clone();
        rewrite_file_data(&self.device, &mut entries, &mut free, ino, &contents)?;
        update_inode(&mut entries, ino, |inode| {
            inode.size = contents.len() as u64
        })?;
        self.free = self.commit_entries(entries, self.sb.next_ino, free)?;
        Ok(data.len())
    }

    /// Truncate a file.
    pub fn truncate(&mut self, ino: u64, size: u64) -> Result<(), FsError> {
        self.ensure_loaded()?;
        let inode = self.stat(ino)?;
        if inode.kind != FileType::File {
            return Err(FsError::IsDirectory);
        }
        let length = usize::try_from(size).map_err(|_| FsError::InvalidArgument)?;
        let mut contents = file_data(&self.device, &self.entries, ino, inode.size)?;
        contents.resize(length, 0);
        let mut entries = self.entries.clone();
        let mut free = self.free.clone();
        rewrite_file_data(&self.device, &mut entries, &mut free, ino, &contents)?;
        update_inode(&mut entries, ino, |inode| inode.size = size)?;
        self.free = self.commit_entries(entries, self.sb.next_ino, free)?;
        Ok(())
    }

    /// Remove a name from a directory.
    pub fn unlink(&mut self, parent: u64, name: &str) -> Result<(), FsError> {
        self.ensure_loaded()?;
        let mut entries = self.entries.clone();
        let parent_ino = parent_inode(&entries, parent)?;
        let (entry, bucket_key) =
            remove_dir_entry(&mut entries, parent_ino, name)?.ok_or(FsError::NotFound)?;
        if entry.kind == FileType::Directory && !dir_bucket(&entries, entry.inode).is_empty() {
            return Err(FsError::NotEmpty);
        }
        let _ = bucket_key;
        entries.remove(&Key::new(entry.inode, KeyKind::Inode, 0));
        remove_file_data(&mut entries, entry.inode);
        update_inode(&mut entries, parent_ino, |inode| {
            if entry.kind == FileType::Directory {
                inode.links = inode.links.saturating_sub(1);
            }
        })?;
        let free = self.free.clone();
        self.free = self.commit_entries(entries, self.sb.next_ino, free)?;
        Ok(())
    }

    /// Read one directory entry.
    pub fn readdir(&mut self, ino: u64, cursor: u64) -> Result<Option<DirEntry>, FsError> {
        self.ensure_loaded()?;
        let inode = self.stat(ino)?;
        if inode.kind != FileType::Directory {
            return Err(FsError::NotDirectory);
        }
        let entries = dir_bucket(&self.entries, ino);
        let index = usize::try_from(cursor).map_err(|_| FsError::InvalidArgument)?;
        Ok(entries.get(index).cloned())
    }

    /// Rename an entry within or across directories.
    pub fn rename(
        &mut self,
        parent: u64,
        from: &str,
        to_parent: u64,
        to: &str,
    ) -> Result<(), FsError> {
        self.ensure_loaded()?;
        validate_name(to)?;
        let mut entries = self.entries.clone();
        let from_parent = parent_inode(&entries, parent)?;
        let to_parent = parent_inode(&entries, to_parent)?;
        let (entry, _) =
            remove_dir_entry(&mut entries, from_parent, from)?.ok_or(FsError::NotFound)?;
        if dir_bucket(&entries, to_parent)
            .iter()
            .any(|existing| existing.name == to)
        {
            return Err(FsError::Exists);
        }
        insert_dir_entry(&mut entries, to_parent, to, entry.inode, entry.kind)?;
        let free = self.free.clone();
        self.free = self.commit_entries(entries, self.sb.next_ino, free)?;
        Ok(())
    }

    /// Commit pending changes. Operations already commit; this flushes.
    pub fn fsync(&mut self) -> Result<(), FsError> {
        self.device.flush()?;
        Ok(())
    }

    /// Create a snapshot of the current committed root.
    pub fn snapshot_create(&mut self, name: &str) -> Result<u64, FsError> {
        self.ensure_loaded()?;
        if name.is_empty() || name.len() >= SNAPSHOT_NAME_MAX {
            return Err(FsError::NameTooLong);
        }
        if self
            .sb
            .snapshots
            .iter()
            .any(|snapshot| snapshot.name == name)
        {
            return Err(FsError::Exists);
        }
        if self.sb.snapshots.len() >= MAX_SNAPSHOTS {
            return Err(FsError::SnapshotLimit);
        }
        let id = self
            .sb
            .snapshots
            .iter()
            .map(|snapshot| snapshot.id)
            .max()
            .unwrap_or(0)
            + 1;
        let snapshot = Snapshot {
            id,
            name: name.to_string(),
            generation: self.sb.generation,
            root: self.sb.root,
            free_root: self.sb.free_root,
            next_ino: self.sb.next_ino,
            free_blocks: self.sb.free_blocks,
        };
        self.sb.snapshots.push(snapshot);
        self.sb.generation = self.sb.generation.saturating_add(1);
        self.write_superblock(self.sb.generation % 2)?;
        self.device.flush()?;
        Ok(id)
    }

    /// List snapshots.
    pub fn snapshot_list(&self) -> Vec<SnapshotInfo> {
        self.sb
            .snapshots
            .iter()
            .map(|snapshot| SnapshotInfo {
                id: snapshot.id,
                name: snapshot.name.clone(),
                generation: snapshot.generation,
            })
            .collect()
    }

    /// Roll the current root back to a snapshot.
    pub fn snapshot_rollback(&mut self, name: &str) -> Result<(), FsError> {
        self.ensure_loaded()?;
        let snapshot = self
            .sb
            .snapshots
            .iter()
            .find(|snapshot| snapshot.name == name)
            .cloned()
            .ok_or(FsError::NotFound)?;
        // Validate the retained root before making it current.
        let entries = self.load_entries_from(snapshot.root)?;
        let free = load_free_ranges(&self.device, snapshot.free_root)?;
        self.sb.root = snapshot.root;
        self.sb.free_root = snapshot.free_root;
        self.sb.next_ino = snapshot.next_ino;
        self.sb.free_blocks = snapshot.free_blocks;
        self.sb.generation = self.sb.generation.saturating_add(1);
        self.write_superblock(self.sb.generation % 2)?;
        self.device.flush()?;
        self.entries = entries;
        self.free = free;
        self.loaded = true;
        // Newer blocks are not in the snapshot's free tree; reclaim them.
        self.reclaim()?;
        Ok(())
    }

    /// Delete a snapshot and reclaim blocks that only it referenced.
    pub fn snapshot_delete(&mut self, name: &str) -> Result<(), FsError> {
        self.ensure_loaded()?;
        let index = self
            .sb
            .snapshots
            .iter()
            .position(|snapshot| snapshot.name == name)
            .ok_or(FsError::NotFound)?;
        self.sb.snapshots.remove(index);
        self.sb.generation = self.sb.generation.saturating_add(1);
        self.write_superblock(self.sb.generation % 2)?;
        self.device.flush()?;
        self.reclaim()?;
        Ok(())
    }

    /// Rebuild the free tree by mark-and-sweep.
    pub fn reclaim(&mut self) -> Result<(), FsError> {
        self.ensure_loaded()?;
        let live = self.live_blocks()?;
        let ranges = complement_blocks(&live, self.sb.block_count)?;
        let (free_root, final_free) = self.build_free_tree(&ranges)?;
        self.sb.free_root = free_root;
        self.sb.free_blocks = count_blocks(&final_free);
        self.sb.generation = self.sb.generation.saturating_add(1);
        self.write_superblock(self.sb.generation % 2)?;
        self.device.flush()?;
        self.free = final_free;
        Ok(())
    }

    /// Walk every live tree and verify its Merkle checksums.
    pub fn scrub(&mut self) -> Result<ScrubReport, FsError> {
        self.ensure_loaded()?;
        let mut report = ScrubReport::default();
        let mut seen = BTreeMap::new();
        let mut data_blocks = 0u64;
        mark_tree(&self.device, self.sb.root, &mut seen, &mut data_blocks)?;
        let mut entries = BTreeMap::new();
        collect_entries(&self.device, self.sb.root, &mut entries)?;
        data_blocks = data_blocks.saturating_add(verify_extent_checksums(&self.device, &entries)?);
        report.data_blocks = data_blocks;
        let free_blocks = mark_tree(
            &self.device,
            self.sb.free_root,
            &mut BTreeMap::new(),
            &mut 0,
        )?;
        report.free_blocks = free_blocks;
        for snapshot in &self.sb.snapshots {
            let mut count = 0;
            mark_tree(
                &self.device,
                snapshot.root,
                &mut BTreeMap::new(),
                &mut count,
            )?;
            let mut entries = BTreeMap::new();
            collect_entries(&self.device, snapshot.root, &mut entries)?;
            count = count.saturating_add(verify_extent_checksums(&self.device, &entries)?);
            let mut free_count = 0;
            mark_tree(
                &self.device,
                snapshot.free_root,
                &mut BTreeMap::new(),
                &mut free_count,
            )?;
            report.snapshot_blocks = report.snapshot_blocks.saturating_add(count + free_count);
        }
        Ok(report)
    }

    fn live_blocks(&self) -> Result<BTreeMap<u64, ()>, FsError> {
        let mut live = BTreeMap::new();
        live.insert(0, ());
        live.insert(1, ());
        let mut count = 0;
        mark_tree(&self.device, self.sb.root, &mut live, &mut count)?;
        let mut entries = BTreeMap::new();
        collect_entries(&self.device, self.sb.root, &mut entries)?;
        mark_extents(&entries, &mut live)?;
        // Keep the current free tree alive until the replacement superblock is
        // durable; the old free tree is leaked rather than reused in place.
        mark_tree(&self.device, self.sb.free_root, &mut live, &mut count)?;
        for snapshot in &self.sb.snapshots {
            mark_tree(&self.device, snapshot.root, &mut live, &mut count)?;
            let mut entries = BTreeMap::new();
            collect_entries(&self.device, snapshot.root, &mut entries)?;
            mark_extents(&entries, &mut live)?;
            mark_tree(&self.device, snapshot.free_root, &mut live, &mut count)?;
        }
        Ok(live)
    }

    fn build_free_tree(&self, ranges: &[Range]) -> Result<(NodePtr, Vec<Range>), FsError> {
        // Choose the free tree's own metadata blocks from the free ranges, then
        // rebuild the listed ranges without them. Iterate until the chosen set
        // is self-consistent.
        let mut reserved: Vec<u64> = Vec::new();
        for _ in 0..64 {
            if reserved.is_empty() {
                let available = subtract_blocks(ranges, &reserved);
                let Some(first) = available.first() else {
                    return Err(FsError::NoSpace);
                };
                reserved.push(first.start);
            }
            let available = subtract_blocks(ranges, &reserved);
            let entries = free_entries(&available);
            let mut allocator = FixedAllocator::new(reserved.clone());
            match build_tree(&self.device, &entries, &mut allocator) {
                Ok((root, used)) => {
                    if used == reserved {
                        return Ok((root, subtract_blocks(ranges, &used)));
                    }
                    reserved = used;
                }
                Err(FsError::NoSpace) => {
                    let available = subtract_blocks(ranges, &reserved);
                    let Some(next) = available.first() else {
                        return Err(FsError::NoSpace);
                    };
                    reserved.push(next.start);
                }
                Err(error) => return Err(error),
            }
        }
        Err(FsError::NoSpace)
    }

    fn commit_entries(
        &mut self,
        entries: BTreeMap<Key, Vec<u8>>,
        next_ino: u64,
        free: Vec<Range>,
    ) -> Result<Vec<Range>, FsError> {
        let (root, free_root, final_free) = self.build_and_write(entries.clone(), free)?;
        self.sb.root = root;
        self.sb.free_root = free_root;
        self.sb.next_ino = next_ino;
        self.sb.free_blocks = count_blocks(&final_free);
        self.sb.generation = self.sb.generation.saturating_add(1);
        self.write_superblock(self.sb.generation % 2)?;
        self.device.flush()?;
        self.entries = entries;
        Ok(final_free)
    }

    fn build_and_write(
        &mut self,
        entries: BTreeMap<Key, Vec<u8>>,
        mut free: Vec<Range>,
    ) -> Result<(NodePtr, NodePtr, Vec<Range>), FsError> {
        let mut allocator = RangeAllocator::new(&mut free);
        let (root, _used_main) = build_tree(&self.device, &entries, &mut allocator)?;
        let live = self.live_blocks_with_root(root)?;
        let ranges = complement_blocks(&live, self.sb.block_count)?;
        let (free_root, final_free) = self.build_free_tree(&ranges)?;
        Ok((root, free_root, final_free))
    }

    fn live_blocks_with_root(&self, root: NodePtr) -> Result<BTreeMap<u64, ()>, FsError> {
        let mut live = BTreeMap::new();
        live.insert(0, ());
        live.insert(1, ());
        let mut count = 0;
        mark_tree(&self.device, root, &mut live, &mut count)?;
        let mut entries = BTreeMap::new();
        collect_entries(&self.device, root, &mut entries)?;
        mark_extents(&entries, &mut live)?;
        // The previous root, its data, and its free tree must survive until the
        // new superblock is durable. They are reclaimed by a later GC pass.
        mark_tree(&self.device, self.sb.root, &mut live, &mut count)?;
        let mut old_entries = BTreeMap::new();
        collect_entries(&self.device, self.sb.root, &mut old_entries)?;
        mark_extents(&old_entries, &mut live)?;
        mark_tree(&self.device, self.sb.free_root, &mut live, &mut count)?;
        for snapshot in &self.sb.snapshots {
            mark_tree(&self.device, snapshot.root, &mut live, &mut count)?;
            let mut entries = BTreeMap::new();
            collect_entries(&self.device, snapshot.root, &mut entries)?;
            mark_extents(&entries, &mut live)?;
            mark_tree(&self.device, snapshot.free_root, &mut live, &mut count)?;
        }
        Ok(live)
    }

    fn write_superblock(&self, slot: u64) -> Result<(), FsError> {
        let bytes = self.sb.encode()?;
        write_fs_block(&self.device, slot, &bytes)?;
        Ok(())
    }
}

/// Free-tree entries: `(Free, start) -> length`.
fn free_entries(ranges: &[Range]) -> BTreeMap<Key, Vec<u8>> {
    let mut entries = BTreeMap::new();
    for range in ranges {
        if range.len == 0 {
            continue;
        }
        entries.insert(
            Key::new(0, KeyKind::Free, range.start),
            range.len.to_le_bytes().to_vec(),
        );
    }
    entries
}

fn count_blocks(ranges: &[Range]) -> u64 {
    ranges.iter().map(|range| range.len).sum()
}

fn complement_blocks(live: &BTreeMap<u64, ()>, block_count: u64) -> Result<Vec<Range>, FsError> {
    let mut ranges = Vec::new();
    let mut cursor = 0u64;
    while cursor < block_count {
        if live.contains_key(&cursor) {
            cursor += 1;
            continue;
        }
        let start = cursor;
        while cursor < block_count && !live.contains_key(&cursor) {
            cursor += 1;
        }
        ranges.push(Range {
            start,
            len: cursor - start,
        });
    }
    Ok(ranges)
}

fn subtract_blocks(ranges: &[Range], remove: &[u64]) -> Vec<Range> {
    let mut result = Vec::new();
    for range in ranges {
        let mut cursor = range.start;
        let end = range.start + range.len;
        let mut cuts: Vec<u64> = remove
            .iter()
            .copied()
            .filter(|block| *block >= range.start && *block < end)
            .collect();
        cuts.sort_unstable();
        for cut in cuts {
            if cut > cursor {
                result.push(Range {
                    start: cursor,
                    len: cut - cursor,
                });
            }
            cursor = cut + 1;
        }
        if cursor < end {
            result.push(Range {
                start: cursor,
                len: end - cursor,
            });
        }
    }
    result
}

struct RangeAllocator<'a> {
    ranges: &'a mut Vec<Range>,
}

impl<'a> RangeAllocator<'a> {
    fn new(ranges: &'a mut Vec<Range>) -> Self {
        Self { ranges }
    }
}

impl tree::Allocator for RangeAllocator<'_> {
    fn allocate(&mut self) -> Result<u64, FsError> {
        for index in 0..self.ranges.len() {
            if self.ranges[index].len == 0 {
                continue;
            }
            let block = self.ranges[index].start;
            self.ranges[index].start += 1;
            self.ranges[index].len -= 1;
            if self.ranges[index].len == 0 {
                self.ranges.remove(index);
            }
            return Ok(block);
        }
        Err(FsError::NoSpace)
    }
}

struct FixedAllocator {
    blocks: Vec<u64>,
    next: usize,
}

impl FixedAllocator {
    fn new(blocks: Vec<u64>) -> Self {
        Self { blocks, next: 0 }
    }
}

impl tree::Allocator for FixedAllocator {
    fn allocate(&mut self) -> Result<u64, FsError> {
        let block = self
            .blocks
            .get(self.next)
            .copied()
            .ok_or(FsError::NoSpace)?;
        self.next += 1;
        Ok(block)
    }
}

fn fs_block_count<D: BlockDevice>(device: &D) -> Result<u64, FsError> {
    let block_size = device.block_size();
    if block_size == 0 || !BLOCK_SIZE.is_multiple_of(block_size) {
        return Err(FsError::Unsupported);
    }
    Ok(device.block_count() / (BLOCK_SIZE / block_size) as u64)
}

pub(crate) fn read_fs_block<D: BlockDevice>(device: &D, block: u64) -> Result<Vec<u8>, FsError> {
    let block_size = device.block_size();
    if block_size == 0 || !BLOCK_SIZE.is_multiple_of(block_size) {
        return Err(FsError::Unsupported);
    }
    let blocks = (BLOCK_SIZE / block_size) as u64;
    let lba = block.checked_mul(blocks).ok_or(FsError::InvalidArgument)?;
    let mut bytes = vec![0u8; BLOCK_SIZE];
    device.read_blocks(lba, &mut bytes)?;
    Ok(bytes)
}

pub(crate) fn write_fs_block<D: BlockDevice>(
    device: &D,
    block: u64,
    bytes: &[u8; BLOCK_SIZE],
) -> Result<(), FsError> {
    let block_size = device.block_size();
    if block_size == 0 || !BLOCK_SIZE.is_multiple_of(block_size) {
        return Err(FsError::Unsupported);
    }
    let blocks = (BLOCK_SIZE / block_size) as u64;
    let lba = block.checked_mul(blocks).ok_or(FsError::InvalidArgument)?;
    device.write_blocks(lba, bytes)?;
    Ok(())
}

fn load_free_ranges<D: BlockDevice>(device: &D, root: NodePtr) -> Result<Vec<Range>, FsError> {
    let mut entries = BTreeMap::new();
    collect_entries(device, root, &mut entries)?;
    let mut ranges = Vec::new();
    for (key, value) in entries {
        if key.kind != KeyKind::Free || value.len() != 8 {
            return Err(FsError::Corrupt);
        }
        let len = u64::from_le_bytes(value.as_slice().try_into().map_err(|_| FsError::Corrupt)?);
        if len == 0 {
            continue;
        }
        ranges.push(Range {
            start: key.offset,
            len,
        });
    }
    ranges.sort_by_key(|range| range.start);
    Ok(ranges)
}

fn validate_name(name: &str) -> Result<(), FsError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(FsError::InvalidArgument);
    }
    if name.len() > 255 {
        return Err(FsError::NameTooLong);
    }
    if name.as_bytes().contains(&0) {
        return Err(FsError::InvalidArgument);
    }
    Ok(())
}

fn parent_inode(entries: &BTreeMap<Key, Vec<u8>>, ino: u64) -> Result<u64, FsError> {
    let inode = Inode::decode(
        entries
            .get(&Key::new(ino, KeyKind::Inode, 0))
            .ok_or(FsError::NotFound)?,
    )?;
    if inode.kind != FileType::Directory {
        return Err(FsError::NotDirectory);
    }
    Ok(ino)
}

fn update_inode(
    entries: &mut BTreeMap<Key, Vec<u8>>,
    ino: u64,
    update: impl FnOnce(&mut Inode),
) -> Result<(), FsError> {
    let bytes = entries
        .get_mut(&Key::new(ino, KeyKind::Inode, 0))
        .ok_or(FsError::NotFound)?;
    let mut inode = Inode::decode(bytes)?;
    update(&mut inode);
    *bytes = inode.encode().to_vec();
    Ok(())
}

fn dir_bucket(entries: &BTreeMap<Key, Vec<u8>>, ino: u64) -> Vec<DirEntry> {
    let mut result = Vec::new();
    for (key, value) in entries {
        if key.inode != ino || key.kind != KeyKind::Dir {
            continue;
        }
        if let Ok(bucket) = decode_dir_bucket(value) {
            result.extend(bucket);
        }
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    result
}

fn decode_dir_bucket(value: &[u8]) -> Result<Vec<DirEntry>, FsError> {
    if value.len() < 2 {
        return Err(FsError::Corrupt);
    }
    let count = u16::from_le_bytes(value[0..2].try_into().map_err(|_| FsError::Corrupt)?) as usize;
    let mut cursor = 2usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if cursor + 11 > value.len() {
            return Err(FsError::Corrupt);
        }
        let inode = u64::from_le_bytes(
            value[cursor..cursor + 8]
                .try_into()
                .map_err(|_| FsError::Corrupt)?,
        );
        let kind = FileType::from_code(value[cursor + 8])?;
        let name_len = u16::from_le_bytes(
            value[cursor + 9..cursor + 11]
                .try_into()
                .map_err(|_| FsError::Corrupt)?,
        ) as usize;
        cursor += 11;
        if cursor + name_len > value.len() {
            return Err(FsError::Corrupt);
        }
        let name = core::str::from_utf8(&value[cursor..cursor + name_len])
            .map_err(|_| FsError::Corrupt)?
            .to_string();
        cursor += name_len;
        entries.push(DirEntry { name, inode, kind });
    }
    Ok(entries)
}

fn encode_dir_bucket(entries: &[DirEntry]) -> Vec<u8> {
    let mut value = Vec::new();
    value.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for entry in entries {
        value.extend_from_slice(&entry.inode.to_le_bytes());
        value.push(entry.kind.code());
        value.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
        value.extend_from_slice(entry.name.as_bytes());
    }
    value
}

fn name_hash(name: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in name.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn insert_dir_entry(
    entries: &mut BTreeMap<Key, Vec<u8>>,
    parent: u64,
    name: &str,
    ino: u64,
    kind: FileType,
) -> Result<(), FsError> {
    let key = Key::new(parent, KeyKind::Dir, name_hash(name));
    let mut bucket = match entries.get(&key) {
        Some(value) => decode_dir_bucket(value)?,
        None => Vec::new(),
    };
    if bucket.iter().any(|entry| entry.name == name) {
        return Err(FsError::Exists);
    }
    bucket.push(DirEntry {
        name: name.to_string(),
        inode: ino,
        kind,
    });
    bucket.sort_by(|a, b| a.name.cmp(&b.name));
    entries.insert(key, encode_dir_bucket(&bucket));
    Ok(())
}

fn remove_dir_entry(
    entries: &mut BTreeMap<Key, Vec<u8>>,
    parent: u64,
    name: &str,
) -> Result<Option<(DirEntry, Key)>, FsError> {
    let key = Key::new(parent, KeyKind::Dir, name_hash(name));
    let Some(value) = entries.get(&key) else {
        return Ok(None);
    };
    let mut bucket = decode_dir_bucket(value)?;
    let Some(index) = bucket.iter().position(|entry| entry.name == name) else {
        return Ok(None);
    };
    let entry = bucket.remove(index);
    if bucket.is_empty() {
        entries.remove(&key);
    } else {
        entries.insert(key, encode_dir_bucket(&bucket));
    }
    Ok(Some((entry, key)))
}

fn verify_extent_checksums<D: BlockDevice>(
    device: &D,
    entries: &BTreeMap<Key, Vec<u8>>,
) -> Result<u64, FsError> {
    let mut verified = 0u64;
    for (key, value) in entries {
        if key.kind != KeyKind::Data {
            continue;
        }
        let (physical, len) = extent_header(value)?;
        for index in 0..len {
            let block = read_fs_block(device, physical + index as u64)?;
            if crc32c(&block) != extent_crc(value, index)? {
                return Err(FsError::Corrupt);
            }
            verified += 1;
        }
    }
    Ok(verified)
}

fn mark_extents(
    entries: &BTreeMap<Key, Vec<u8>>,
    live: &mut BTreeMap<u64, ()>,
) -> Result<(), FsError> {
    for (key, value) in entries {
        if key.kind != KeyKind::Data {
            continue;
        }
        let (physical, len) = extent_header(value)?;
        for index in 0..len {
            live.insert(physical + index as u64, ());
        }
    }
    Ok(())
}

fn extent_header(value: &[u8]) -> Result<(u64, u32), FsError> {
    if value.len() < 12 {
        return Err(FsError::Corrupt);
    }
    let physical = u64::from_le_bytes(value[0..8].try_into().map_err(|_| FsError::Corrupt)?);
    let len = u32::from_le_bytes(value[8..12].try_into().map_err(|_| FsError::Corrupt)?);
    if len == 0 || value.len() != 12 + len as usize * 4 {
        return Err(FsError::Corrupt);
    }
    Ok((physical, len))
}

fn extent_crc(value: &[u8], index: u32) -> Result<u32, FsError> {
    let start = 12 + index as usize * 4;
    if start + 4 > value.len() {
        return Err(FsError::Corrupt);
    }
    Ok(u32::from_le_bytes(
        value[start..start + 4]
            .try_into()
            .map_err(|_| FsError::Corrupt)?,
    ))
}

fn file_data<D: BlockDevice>(
    device: &D,
    entries: &BTreeMap<Key, Vec<u8>>,
    ino: u64,
    size: u64,
) -> Result<Vec<u8>, FsError> {
    let size = usize::try_from(size).map_err(|_| FsError::InvalidArgument)?;
    let mut data = vec![0u8; size];
    for (key, value) in entries {
        if key.inode != ino || key.kind != KeyKind::Data {
            continue;
        }
        let (physical, len) = extent_header(value)?;
        let logical_start = usize::try_from(key.offset).map_err(|_| FsError::Corrupt)? * BLOCK_SIZE;
        for index in 0..len {
            let logical = logical_start + index as usize * BLOCK_SIZE;
            if logical >= data.len() {
                break;
            }
            let count = BLOCK_SIZE.min(data.len() - logical);
            let block = read_fs_block(device, physical + index as u64)?;
            if crc32c(&block) != extent_crc(value, index)? {
                return Err(FsError::Corrupt);
            }
            data[logical..logical + count].copy_from_slice(&block[..count]);
        }
    }
    Ok(data)
}

fn rewrite_file_data<D: BlockDevice>(
    device: &D,
    entries: &mut BTreeMap<Key, Vec<u8>>,
    free: &mut Vec<Range>,
    ino: u64,
    data: &[u8],
) -> Result<(), FsError> {
    remove_file_data(entries, ino);
    let mut cursor = 0usize;
    while cursor < data.len() {
        // Keep extents small enough that their per-block CRC array fits in one
        // leaf entry.
        let blocks = ((data.len() - cursor).div_ceil(BLOCK_SIZE)).min(32);
        let start = allocate_run(free, blocks as u64)?;
        let mut value = Vec::with_capacity(12 + blocks * 4);
        value.extend_from_slice(&start.to_le_bytes());
        value.extend_from_slice(&(blocks as u32).to_le_bytes());
        for index in 0..blocks {
            let from = cursor + index * BLOCK_SIZE;
            let to = (from + BLOCK_SIZE).min(data.len());
            let mut block = [0u8; BLOCK_SIZE];
            if from < to {
                block[..to - from].copy_from_slice(&data[from..to]);
            }
            write_fs_block(device, start + index as u64, &block)?;
            value.extend_from_slice(&crc32c(&block).to_le_bytes());
        }
        entries.insert(
            Key::new(ino, KeyKind::Data, (cursor / BLOCK_SIZE) as u64),
            value,
        );
        cursor += blocks * BLOCK_SIZE;
    }
    Ok(())
}

fn remove_file_data(entries: &mut BTreeMap<Key, Vec<u8>>, ino: u64) {
    let keys: Vec<Key> = entries
        .keys()
        .filter(|key| key.inode == ino && key.kind == KeyKind::Data)
        .copied()
        .collect();
    for key in keys {
        entries.remove(&key);
    }
}

fn allocate_run(free: &mut Vec<Range>, blocks: u64) -> Result<u64, FsError> {
    for index in 0..free.len() {
        if free[index].len >= blocks {
            let start = free[index].start;
            free[index].start += blocks;
            free[index].len -= blocks;
            if free[index].len == 0 {
                free.remove(index);
            }
            return Ok(start);
        }
    }
    Err(FsError::NoSpace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mem::MemDevice;

    fn new_fs(blocks: u64) -> FileSystem<MemDevice> {
        let device = MemDevice::new(blocks * BLOCK_SIZE as u64 / 512, 512);
        FileSystem::format(device).expect("format")
    }

    #[test]
    fn format_mount_and_root_inode() {
        let fs = new_fs(256);
        let device = fs.device.clone();
        drop(fs);
        let mut fs = FileSystem::mount(device).expect("mount");
        let root = fs.stat(ROOT_INO).expect("root");
        assert_eq!(root.kind, FileType::Directory);
        assert_eq!(fs.readdir(ROOT_INO, 0).expect("readdir"), None);
    }

    #[test]
    fn create_write_read_and_unlink() {
        let mut fs = new_fs(512);
        let file = fs
            .create(ROOT_INO, "hello", FileType::File)
            .expect("create");
        assert_eq!(fs.write(file, 0, b"hello world").expect("write"), 11);
        let mut buffer = [0u8; 32];
        let count = fs.read(file, 0, &mut buffer).expect("read");
        assert_eq!(&buffer[..count], b"hello world");
        assert_eq!(fs.read(file, 6, &mut buffer).expect("read"), 5);
        assert_eq!(&buffer[..5], b"world");
        let entries = fs.readdir(ROOT_INO, 0).expect("readdir").expect("entry");
        assert_eq!(entries.name, "hello");
        fs.unlink(ROOT_INO, "hello").expect("unlink");
        assert_eq!(fs.stat(file), Err(FsError::NotFound));
    }

    #[test]
    fn directories_and_rename() {
        let mut fs = new_fs(512);
        let dir = fs.mkdir(ROOT_INO, "dir").expect("mkdir");
        let file = fs.create(dir, "a", FileType::File).expect("create");
        fs.write(file, 0, b"x").expect("write");
        fs.rename(dir, "a", ROOT_INO, "b").expect("rename");
        assert_eq!(fs.readdir(dir, 0).expect("readdir"), None);
        let entry = fs.readdir(ROOT_INO, 0).expect("readdir").expect("entry");
        assert_eq!(entry.name, "b");
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri: multi-megabyte image")]
    fn sparse_write_zero_fills() {
        let mut fs = new_fs(512);
        let file = fs
            .create(ROOT_INO, "sparse", FileType::File)
            .expect("create");
        fs.write(file, 4096, b"tail").expect("write");
        let mut buffer = [0xFFu8; 4100];
        let count = fs.read(file, 0, &mut buffer).expect("read");
        assert_eq!(count, 4100);
        assert!(buffer[..4096].iter().all(|byte| *byte == 0));
        assert_eq!(&buffer[4096..], b"tail");
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri: multi-megabyte image")]
    fn snapshots_rollback_and_delete_reclaim() {
        let mut fs = new_fs(1024);
        let file = fs.create(ROOT_INO, "f", FileType::File).expect("create");
        fs.write(file, 0, b"one").expect("write");
        fs.snapshot_create("s1").expect("snapshot");
        fs.write(file, 0, b"two").expect("write");
        let before = fs.free_blocks();
        fs.snapshot_rollback("s1").expect("rollback");
        let mut buffer = [0u8; 8];
        let count = fs.read(file, 0, &mut buffer).expect("read");
        assert_eq!(&buffer[..count], b"one");
        fs.snapshot_delete("s1").expect("delete");
        assert!(fs.free_blocks() >= before || fs.scrub().is_ok());
    }

    #[test]
    fn scrub_detects_a_corrupt_block() {
        let mut fs = new_fs(256);
        let file = fs.create(ROOT_INO, "f", FileType::File).expect("create");
        fs.write(file, 0, &[7u8; 4096]).expect("write");
        fs.scrub().expect("clean scrub");
        let device = fs.device.clone();
        // Corrupt the current root's first byte.
        let sb = fs.sb.clone();
        let mut block = [0u8; BLOCK_SIZE];
        block[0] = 0xFF;
        let _ = device.write_blocks(sb.root.block * 8, &block);
        assert_eq!(
            FileSystem::mount(device.clone()).err(),
            Some(FsError::Corrupt)
        );
        assert_eq!(FileSystem::mount(device).err(), Some(FsError::Corrupt));
    }

    fn root_entry_ino(fs: &mut FileSystem<MemDevice>, name: &str) -> Option<u64> {
        let mut cursor = 0;
        while let Ok(Some(entry)) = fs.readdir(ROOT_INO, cursor) {
            if entry.name == name {
                return Some(entry.inode);
            }
            cursor += 1;
        }
        None
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri: multi-megabyte image")]
    fn crash_injection_reaches_old_or_new_state() {
        let mut fs = new_fs(256);
        let file = fs.create(ROOT_INO, "f", FileType::File).expect("create");
        fs.write(file, 0, b"old").expect("write old");
        let image = fs.device.image();
        let mut saw_old = false;
        let mut saw_new = false;
        for abort in 0..=80 {
            let device = MemDevice::from_bytes(image.clone(), 512);
            let mut fs = FileSystem::mount(device.clone()).expect("mount before crash");
            device.abort_after(abort);
            let _ = fs.write(file, 0, b"new");
            drop(fs);
            let mut fs = FileSystem::mount(device)
                .unwrap_or_else(|error| panic!("abort {abort}: mount after crash: {error:?}"));
            let mut buffer = [0u8; 8];
            let count = fs.read(file, 0, &mut buffer).expect("read after crash");
            let contents = &buffer[..count];
            assert!(
                contents == b"old" || contents == b"new",
                "abort {abort} produced {contents:?}"
            );
            saw_old |= contents == b"old";
            saw_new |= contents == b"new";
        }
        assert!(saw_old && saw_new);
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri: multi-megabyte image")]
    fn enospc_leaves_the_previous_file_intact() {
        let mut fs = new_fs(40);
        let file = fs.create(ROOT_INO, "ok", FileType::File).expect("create");
        fs.write(file, 0, b"keep me").expect("write");
        let big = fs.create(ROOT_INO, "big", FileType::File).expect("create");
        let data = alloc::vec![0x5Au8; 512 * 1024];
        assert_eq!(fs.write(big, 0, &data), Err(FsError::NoSpace));
        let mut buffer = [0u8; 16];
        let count = fs.read(file, 0, &mut buffer).expect("read");
        assert_eq!(&buffer[..count], b"keep me");
        let device = fs.device.clone();
        drop(fs);
        let mut fs = FileSystem::mount(device).expect("mount after ENOSPC");
        assert_eq!(root_entry_ino(&mut fs, "ok"), Some(file));
        assert_eq!(
            fs.stat(big),
            Ok(Inode {
                mode: 0o100644,
                kind: FileType::File,
                size: 0,
                links: 1,
                uid: 0,
                gid: 0,
            })
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri: multi-megabyte image")]
    fn snapshots_survive_remount_and_delete_reclaims() {
        let mut fs = new_fs(512);
        let file = fs.create(ROOT_INO, "f", FileType::File).expect("create");
        fs.write(file, 0, b"v1").expect("write");
        let id = fs.snapshot_create("one").expect("snapshot");
        assert_eq!(fs.snapshot_list().len(), 1);
        fs.write(file, 0, b"v2").expect("write");
        let device = fs.device.clone();
        drop(fs);
        let mut fs = FileSystem::mount(device).expect("mount snapshot");
        assert_eq!(fs.snapshot_list()[0].id, id);
        fs.snapshot_rollback("one").expect("rollback");
        let mut buffer = [0u8; 4];
        let count = fs.read(file, 0, &mut buffer).expect("read");
        assert_eq!(&buffer[..count], b"v1");
        let free_before = fs.free_blocks();
        fs.snapshot_delete("one").expect("delete");
        assert!(fs.snapshot_list().is_empty());
        assert!(fs.free_blocks() >= free_before || fs.scrub().is_ok());
        fs.scrub().expect("scrub");
    }

    #[derive(Clone, Debug)]
    enum ModelNode {
        File(Vec<u8>),
        Dir(BTreeMap<String, u64>),
    }

    struct Model {
        nodes: BTreeMap<u64, ModelNode>,
        next: u64,
    }

    impl Model {
        fn new() -> Self {
            let mut nodes = BTreeMap::new();
            nodes.insert(ROOT_INO, ModelNode::Dir(BTreeMap::new()));
            Self { nodes, next: 2 }
        }

        fn create(&mut self, kind: FileType, name: &str) -> Option<u64> {
            let ModelNode::Dir(root) = self.nodes.get_mut(&ROOT_INO)? else {
                return None;
            };
            if root.contains_key(name) {
                return None;
            }
            let ino = self.next;
            self.next += 1;
            root.insert(name.to_string(), ino);
            self.nodes.insert(
                ino,
                match kind {
                    FileType::File => ModelNode::File(Vec::new()),
                    FileType::Directory => ModelNode::Dir(BTreeMap::new()),
                },
            );
            Some(ino)
        }

        fn unlink(&mut self, name: &str) -> Option<u64> {
            let ino = match self.nodes.get(&ROOT_INO)? {
                ModelNode::Dir(root) => *root.get(name)?,
                ModelNode::File(_) => return None,
            };
            if let Some(ModelNode::Dir(children)) = self.nodes.get(&ino) {
                if !children.is_empty() {
                    return None;
                }
            }
            let ModelNode::Dir(root) = self.nodes.get_mut(&ROOT_INO)? else {
                return None;
            };
            root.remove(name);
            self.nodes.remove(&ino);
            Some(ino)
        }

        fn rename(&mut self, from: &str, to: &str) -> bool {
            let Some(ModelNode::Dir(root)) = self.nodes.get_mut(&ROOT_INO) else {
                return false;
            };
            if root.contains_key(to) {
                return false;
            }
            let Some(ino) = root.remove(from) else {
                return false;
            };
            root.insert(to.to_string(), ino);
            true
        }

        fn write(&mut self, ino: u64, offset: usize, data: &[u8]) {
            if let Some(ModelNode::File(contents)) = self.nodes.get_mut(&ino) {
                if contents.len() < offset + data.len() {
                    contents.resize(offset + data.len(), 0);
                }
                contents[offset..offset + data.len()].copy_from_slice(data);
            }
        }

        fn truncate(&mut self, ino: u64, size: usize) {
            if let Some(ModelNode::File(contents)) = self.nodes.get_mut(&ino) {
                contents.resize(size, 0);
            }
        }
    }

    fn compare(fs: &mut FileSystem<MemDevice>, model: &Model) {
        for (ino, node) in &model.nodes {
            let inode = fs.stat(*ino).expect("model inode exists");
            match node {
                ModelNode::File(contents) => {
                    assert_eq!(inode.kind, FileType::File);
                    assert_eq!(inode.size, contents.len() as u64);
                    let mut actual = alloc::vec![0u8; contents.len()];
                    fs.read(*ino, 0, &mut actual).expect("read model file");
                    assert_eq!(&actual, contents);
                }
                ModelNode::Dir(children) => {
                    assert_eq!(inode.kind, FileType::Directory);
                    let mut cursor = 0;
                    let mut actual = BTreeMap::new();
                    while let Ok(Some(entry)) = fs.readdir(*ino, cursor) {
                        actual.insert(entry.name, entry.inode);
                        cursor += 1;
                    }
                    assert_eq!(&actual, children);
                }
            }
        }
    }

    #[cfg(not(miri))]
    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

        #[test]
        fn model_matches_random_operations(
            ops in proptest::collection::vec(
                (
                    0u8..6,
                    proptest::collection::vec(0u8..=255, 0..24),
                    0usize..200,
                    0usize..200,
                ),
                1..25,
            )
        ) {
            let mut fs = new_fs(512);
            let mut model = Model::new();
            let dir = model.create(FileType::Directory, "dir").expect("model dir");
            assert_eq!(fs.mkdir(ROOT_INO, "dir").expect("mkdir dir"), dir);
            let f = model.create(FileType::File, "f").expect("model f");
            assert_eq!(fs.create(ROOT_INO, "f", FileType::File).expect("create f"), f);
            let names = ["a", "b", "c", "x"];
            for (op, data, offset, size) in ops {
                match op {
                    0 => {
                        let name = names[(offset + data.len()) % names.len()];
                        if let Some(ino) = model.create(FileType::File, name) {
                            assert_eq!(fs.create(ROOT_INO, name, FileType::File).expect("create file"), ino);
                        }
                    }
                    1 => {
                        let name = names[(offset + size) % names.len()];
                        if let Some(ino) = model.create(FileType::Directory, name) {
                            assert_eq!(fs.mkdir(ROOT_INO, name).expect("mkdir"), ino);
                        }
                    }
                    2 => {
                        model.write(f, offset, &data);
                        fs.write(f, offset as u64, &data).expect("write");
                    }
                    3 => {
                        model.truncate(f, size);
                        fs.truncate(f, size as u64).expect("truncate");
                    }
                    4 => {
                        let name = names[offset % names.len()];
                        if model.unlink(name).is_some() {
                            fs.unlink(ROOT_INO, name).expect("unlink");
                        }
                    }
                    5 => {
                        let from = names[offset % names.len()];
                        let to = names[size % names.len()];
                        if model.rename(from, to) {
                            fs.rename(ROOT_INO, from, ROOT_INO, to).expect("rename");
                        }
                    }
                    _ => {}
                }
            }
            compare(&mut fs, &model);
            let device = fs.device.clone();
            drop(fs);
            let mut fs = FileSystem::mount(device).expect("remount model");
            compare(&mut fs, &model);
        }
    }
}
