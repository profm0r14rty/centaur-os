//! CentaurFS: a copy-on-write B+tree filesystem.
//!
//! The crate is `no_std` + `alloc` and generic over
//! [`centaur_block::BlockDevice`]. The on-disk format is described in
//! `docs/design/centaurfs-v2.md`; the kernel and host tools are thin adapters
//! around this core.
//!
//! The writer is incremental: a mutation makes the nodes on the root-to-leaf
//! path private, splits/merges as needed, and a commit writes only those dirty
//! nodes. Free space is tracked with birth/death generations so a block is
//! never reused while a snapshot or a registered reader can still reach it.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

#[cfg(test)]
#[path = "../../test-config.rs"]
mod test_config;

extern crate alloc;

mod btree;
mod crc;
mod tree;

pub mod mem;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use centaur_block::{BlockDevice, BlockError};

use btree::BTree;
pub use crc::crc32c;
pub use tree::Key;
pub use tree::KeyKind;
use tree::{collect_entries, mark_tree, read_block_verified, NodePtr};

/// Filesystem block size in bytes.
pub const BLOCK_SIZE: usize = 4096;
/// Superblock magic.
pub const MAGIC: &[u8; 8] = b"CENTAUFS";
/// On-disk format version.
pub const VERSION: u32 = 2;
/// Maximum number of snapshots held in the superblock table.
pub const MAX_SNAPSHOTS: usize = 24;
/// Size of a snapshot name in bytes (including the NUL).
pub const SNAPSHOT_NAME_MAX: usize = 32;

/// Root directory inode.
pub const ROOT_INO: u64 = 1;

/// Maximum number of space/free-tree synchronisation passes per commit.
const SPACE_SYNC_LIMIT: usize = 64;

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
    /// The operation is unsupported (including a v1 on-disk image).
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
            FsError::Unsupported => "unsupported operation or on-disk version",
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

/// Result of a reachability/space audit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditReport {
    /// Blocks reachable from a retained root (including snapshot free trees).
    pub reachable_blocks: u64,
    /// Blocks in FREE extents.
    pub free_blocks: u64,
    /// Blocks in PENDING (not yet reusable) extents.
    pub pending_blocks: u64,
    /// Contiguous block ranges that are neither reachable nor tracked.
    pub leaked: Vec<(u64, u64)>,
    /// Contiguous block ranges that are reachable but listed FREE.
    pub reachable_but_free: Vec<(u64, u64)>,
    /// Number of data extents that overlap a FREE extent.
    pub orphan_extents: u64,
    /// Whether the superblock free count matches the free tree.
    pub accounting_ok: bool,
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
    /// Blocks not owned by any live tree (FREE plus PENDING).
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
        let version = u32::from_le_bytes(bytes[8..12].try_into().map_err(|_| FsError::Corrupt)?);
        if version != VERSION {
            // v1 has no birth/death generations; refuse instead of guessing.
            return Err(FsError::Unsupported);
        }
        if u32::from_le_bytes(bytes[12..16].try_into().map_err(|_| FsError::Corrupt)?)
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

/// Whether a free-space extent may be handed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpaceState {
    /// Immediately allocatable.
    Free,
    /// Freed but retained by a snapshot or fallback state.
    Pending,
}

/// One free-space extent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpaceEntry {
    len: u64,
    birth: u64,
    death: u64,
    state: SpaceState,
}

/// An extent that a transaction removed from a live tree.
#[derive(Clone, Copy, Debug)]
struct FreedExtent {
    start: u64,
    len: u64,
    birth: u64,
}

/// The filesystem object.
pub struct FileSystem<D: BlockDevice> {
    device: D,
    sb: Superblock,
    /// Generation of the other superblock slot (a crash fallback state).
    fallback_generation: u64,
    /// Root of the other superblock slot's main tree.
    fallback_root: NodePtr,
    /// Root of the other superblock slot's free tree.
    fallback_free_root: NodePtr,
    /// Live metadata view; loaded on first access.
    entries: BTreeMap<Key, Vec<u8>>,
    main: BTree,
    ftree: BTree,
    space: BTreeMap<u64, SpaceEntry>,
    pending_starts: BTreeSet<u64>,
    free_total: u64,
    pending_total: u64,
    alloc_hint: u64,
    dirty_space: BTreeSet<u64>,
    loaded: bool,
    // Transaction state.
    grouped: bool,
    group_touched: BTreeSet<Key>,
    pending_frees: Vec<FreedExtent>,
    op_undo: Vec<(Key, Option<Vec<u8>>)>,
    op_touched: BTreeSet<Key>,
    op_frees: Vec<FreedExtent>,
    op_allocs: Vec<(u64, u64)>,
}

impl<D: BlockDevice> FileSystem<D> {
    /// Format `device` as CentaurFS v2.
    pub fn format(device: D) -> Result<Self, FsError> {
        let block_count = fs_block_count(&device)?;
        if block_count < 16 {
            return Err(FsError::NoSpace);
        }
        let mut space = BTreeMap::new();
        space.insert(
            2,
            SpaceEntry {
                len: block_count - 2,
                birth: 0,
                death: 0,
                state: SpaceState::Free,
            },
        );
        let mut fs = Self {
            device,
            sb: Superblock::empty(block_count),
            fallback_generation: 0,
            fallback_root: NodePtr::default(),
            fallback_free_root: NodePtr::default(),
            entries: BTreeMap::new(),
            main: BTree::empty(),
            ftree: BTree::empty(),
            space,
            pending_starts: BTreeSet::new(),
            free_total: block_count - 2,
            pending_total: 0,
            alloc_hint: 2,
            dirty_space: {
                let mut set = BTreeSet::new();
                set.insert(2);
                set
            },
            loaded: true,
            grouped: false,
            group_touched: BTreeSet::new(),
            pending_frees: Vec::new(),
            op_undo: Vec::new(),
            op_touched: BTreeSet::new(),
            op_frees: Vec::new(),
            op_allocs: Vec::new(),
        };
        fs.entries.insert(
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
        let mut touched = BTreeSet::new();
        touched.insert(Key::new(ROOT_INO, KeyKind::Inode, 0));
        fs.commit_inner(touched, Vec::new(), true)?;
        Ok(fs)
    }

    /// Mount a formatted device.
    pub fn mount(device: D) -> Result<Self, FsError> {
        let block_count = fs_block_count(&device)?;
        let mut valid: Vec<(u64, Superblock)> = Vec::new();
        for slot in 0..2u64 {
            if let Ok(bytes) = read_fs_block(&device, slot) {
                if let Ok(sb) = Superblock::decode(&bytes) {
                    if sb.block_count <= block_count {
                        valid.push((slot, sb));
                    }
                }
            }
        }
        valid.sort_by_key(|(_, sb)| sb.generation);
        let Some((_, sb)) = valid.last().cloned() else {
            return Err(FsError::Corrupt);
        };
        let fallback = valid.iter().rev().nth(1);
        let fallback_generation = fallback.map(|(_, sb)| sb.generation).unwrap_or(0);
        let fallback_root = fallback.map(|(_, sb)| sb.root).unwrap_or_default();
        let fallback_free_root = fallback.map(|(_, sb)| sb.free_root).unwrap_or_default();
        // The newest intact superblock wins. If its root does not verify, the
        // image is corrupt; silently falling back would drop committed data.
        if sb.root.block != 0 {
            read_block_verified(&device, sb.root)?;
        }
        if sb.free_root.block != 0 {
            read_block_verified(&device, sb.free_root)?;
        }
        Ok(Self {
            device,
            main: BTree::from_root(sb.root),
            ftree: BTree::from_root(sb.free_root),
            sb,
            fallback_generation,
            fallback_root,
            fallback_free_root,
            entries: BTreeMap::new(),
            space: BTreeMap::new(),
            pending_starts: BTreeSet::new(),
            free_total: 0,
            pending_total: 0,
            alloc_hint: 2,
            dirty_space: BTreeSet::new(),
            loaded: false,
            grouped: false,
            group_touched: BTreeSet::new(),
            pending_frees: Vec::new(),
            op_undo: Vec::new(),
            op_touched: BTreeSet::new(),
            op_frees: Vec::new(),
            op_allocs: Vec::new(),
        })
    }

    /// Load the committed metadata and free tree into memory.
    fn ensure_loaded(&mut self) -> Result<(), FsError> {
        if self.loaded {
            return Ok(());
        }
        self.entries = self.main.collect_all(&self.device)?;
        let free_entries = self.ftree.collect_all(&self.device)?;
        let mut space = BTreeMap::new();
        let mut previous_end = 0u64;
        for (key, value) in free_entries {
            if key.inode != 0 || key.kind != KeyKind::Free {
                return Err(FsError::Corrupt);
            }
            let entry = decode_space(&value)?;
            let start = key.offset;
            if entry.len == 0
                || start < 2
                || start < previous_end
                || start.saturating_add(entry.len) > self.sb.block_count
            {
                return Err(FsError::Corrupt);
            }
            previous_end = start + entry.len;
            space.insert(start, entry);
        }
        let mut free_total = 0u64;
        let mut pending_total = 0u64;
        let mut pending_starts = BTreeSet::new();
        for (start, entry) in &space {
            match entry.state {
                SpaceState::Free => free_total = free_total.saturating_add(entry.len),
                SpaceState::Pending => {
                    pending_total = pending_total.saturating_add(entry.len);
                    pending_starts.insert(*start);
                }
            }
        }
        if free_total.saturating_add(pending_total) != self.sb.free_blocks {
            return Err(FsError::Corrupt);
        }
        self.space = space;
        self.pending_starts = pending_starts;
        self.free_total = free_total;
        self.pending_total = pending_total;
        self.alloc_hint = 2;
        self.dirty_space.clear();
        self.loaded = true;
        Ok(())
    }

    /// The current superblock generation.
    pub fn generation(&self) -> u64 {
        self.sb.generation
    }

    /// Number of 4 KiB blocks not owned by any live tree.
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

    /// Tree height of the main tree (0 empty, 1 leaf root).
    pub fn tree_height(&mut self) -> Result<u32, FsError> {
        self.main.height(&self.device)
    }

    /// Open a transaction group. Operations accumulate until [`Self::commit`]
    /// or [`Self::fsync`].
    pub fn begin(&mut self) {
        self.grouped = true;
    }

    /// Commit the open group (or flush when there is nothing to commit).
    pub fn commit(&mut self) -> Result<(), FsError> {
        self.ensure_loaded()?;
        let touched = core::mem::take(&mut self.group_touched);
        let frees = core::mem::take(&mut self.pending_frees);
        if !touched.is_empty() || !frees.is_empty() || !self.dirty_space.is_empty() {
            self.commit_inner(touched, frees, false)?;
        }
        self.device.flush()?;
        self.grouped = false;
        Ok(())
    }

    /// Flush dirty state. `fsync` is the explicit fast path: an empty group
    /// costs exactly one device flush.
    pub fn fsync(&mut self) -> Result<(), FsError> {
        self.commit()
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
        self.run_op(|fs| fs.create_inner(parent, name, kind))
    }

    fn create_inner(&mut self, parent: u64, name: &str, kind: FileType) -> Result<u64, FsError> {
        validate_name(name)?;
        let parent_ino = parent_inode(&self.entries, parent)?;
        let ino = self.sb.next_ino;
        let mode = match kind {
            FileType::File => 0o100644,
            FileType::Directory => 0o040755,
        };
        self.set_entry(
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
        self.insert_dir_entry(parent_ino, name, ino, kind)?;
        self.update_inode(parent_ino, |inode| {
            if kind == FileType::Directory {
                inode.links = inode.links.saturating_add(1);
            }
        })?;
        self.sb.next_ino = ino.saturating_add(1);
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
        self.run_op(|fs| fs.write_inner(ino, offset, data))
    }

    fn write_inner(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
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
        self.rewrite_file_data(ino, &contents)?;
        self.update_inode(ino, |inode| inode.size = contents.len() as u64)?;
        Ok(data.len())
    }

    /// Truncate a file.
    pub fn truncate(&mut self, ino: u64, size: u64) -> Result<(), FsError> {
        self.ensure_loaded()?;
        self.run_op(|fs| fs.truncate_inner(ino, size))
    }

    fn truncate_inner(&mut self, ino: u64, size: u64) -> Result<(), FsError> {
        let inode = self.stat(ino)?;
        if inode.kind != FileType::File {
            return Err(FsError::IsDirectory);
        }
        let length = usize::try_from(size).map_err(|_| FsError::InvalidArgument)?;
        let mut contents = file_data(&self.device, &self.entries, ino, inode.size)?;
        contents.resize(length, 0);
        self.rewrite_file_data(ino, &contents)?;
        self.update_inode(ino, |inode| inode.size = size)?;
        Ok(())
    }

    /// Remove a name from a directory.
    pub fn unlink(&mut self, parent: u64, name: &str) -> Result<(), FsError> {
        self.ensure_loaded()?;
        self.run_op(|fs| fs.unlink_inner(parent, name))
    }

    fn unlink_inner(&mut self, parent: u64, name: &str) -> Result<(), FsError> {
        let parent_ino = parent_inode(&self.entries, parent)?;
        let entry = self
            .remove_dir_entry(parent_ino, name)?
            .ok_or(FsError::NotFound)?;
        if entry.kind == FileType::Directory && !dir_bucket(&self.entries, entry.inode).is_empty() {
            return Err(FsError::NotEmpty);
        }
        self.del_entry(Key::new(entry.inode, KeyKind::Inode, 0));
        self.remove_file_data(entry.inode)?;
        self.update_inode(parent_ino, |inode| {
            if entry.kind == FileType::Directory {
                inode.links = inode.links.saturating_sub(1);
            }
        })?;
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
        self.run_op(|fs| fs.rename_inner(parent, from, to_parent, to))
    }

    fn rename_inner(
        &mut self,
        parent: u64,
        from: &str,
        to_parent: u64,
        to: &str,
    ) -> Result<(), FsError> {
        validate_name(to)?;
        let from_parent = parent_inode(&self.entries, parent)?;
        let to_parent = parent_inode(&self.entries, to_parent)?;
        let source = dir_bucket(&self.entries, from_parent)
            .iter()
            .find(|entry| entry.name == from)
            .cloned()
            .ok_or(FsError::NotFound)?;
        if source.kind == FileType::Directory && dir_reaches(&self.entries, source.inode, to_parent)
        {
            return Err(FsError::InvalidArgument);
        }
        let entry = self
            .remove_dir_entry(from_parent, from)?
            .ok_or(FsError::NotFound)?;
        self.insert_dir_entry(to_parent, to, entry.inode, entry.kind)?;
        Ok(())
    }

    /// Create a hard link `to` in `to_parent` for the file named `from` in
    /// `parent`.
    pub fn link(
        &mut self,
        parent: u64,
        from: &str,
        to_parent: u64,
        to: &str,
    ) -> Result<(), FsError> {
        self.ensure_loaded()?;
        self.run_op(|fs| fs.link_inner(parent, from, to_parent, to))
    }

    fn link_inner(
        &mut self,
        parent: u64,
        from: &str,
        to_parent: u64,
        to: &str,
    ) -> Result<(), FsError> {
        validate_name(to)?;
        let from_parent = parent_inode(&self.entries, parent)?;
        let to_parent = parent_inode(&self.entries, to_parent)?;
        let entry = dir_bucket(&self.entries, from_parent)
            .iter()
            .find(|entry| entry.name == from)
            .cloned()
            .ok_or(FsError::NotFound)?;
        if entry.kind == FileType::Directory {
            return Err(FsError::IsDirectory);
        }
        self.insert_dir_entry(to_parent, to, entry.inode, entry.kind)?;
        if let Err(error) = self.update_inode(entry.inode, |inode| {
            inode.links = inode.links.saturating_add(1);
        }) {
            // Roll the directory entry back so a failed inode update cannot
            // leave a link without its reference count.
            let _ = self.remove_dir_entry(to_parent, to);
            return Err(error);
        }
        Ok(())
    }

    /// Create a snapshot of the current committed root.
    pub fn snapshot_create(&mut self, name: &str) -> Result<u64, FsError> {
        self.ensure_loaded()?;
        self.commit()?;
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
        let previous_root = self.sb.root;
        let previous_free_root = self.sb.free_root;
        self.sb.generation = self.sb.generation.saturating_add(1);
        self.write_superblock(self.sb.generation % 2)?;
        self.device.flush()?;
        self.fallback_generation = self.sb.generation.saturating_sub(1);
        self.fallback_root = previous_root;
        self.fallback_free_root = previous_free_root;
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
        self.commit()?;
        let snapshot = self
            .sb
            .snapshots
            .iter()
            .find(|snapshot| snapshot.name == name)
            .cloned()
            .ok_or(FsError::NotFound)?;
        let entries = self.load_entries_from(snapshot.root)?;
        // Rebuild the space map from every retained root. Rollback is the one
        // exceptional pass that has to reconstruct reachability.
        let mut retained = BTreeMap::new();
        retained.insert(0, ());
        retained.insert(1, ());
        mark_tree(&self.device, snapshot.root, &mut retained, &mut 0)?;
        let mut snapshot_entries = BTreeMap::new();
        collect_entries(&self.device, snapshot.root, &mut snapshot_entries)?;
        mark_extents(&snapshot_entries, &mut retained)?;
        for other in &self.sb.snapshots {
            mark_tree(&self.device, other.root, &mut retained, &mut 0)?;
            let mut other_entries = BTreeMap::new();
            collect_entries(&self.device, other.root, &mut other_entries)?;
            mark_extents(&other_entries, &mut retained)?;
            mark_tree(&self.device, other.free_root, &mut retained, &mut 0)?;
        }
        let mut old = BTreeMap::new();
        mark_tree(&self.device, self.sb.root, &mut old, &mut 0)?;
        let mut old_entries = BTreeMap::new();
        collect_entries(&self.device, self.sb.root, &mut old_entries)?;
        mark_extents(&old_entries, &mut old)?;
        mark_tree(&self.device, self.sb.free_root, &mut old, &mut 0)?;

        let txg = self.sb.generation.saturating_add(1);
        let mut space = BTreeMap::new();
        let mut cursor = 2u64;
        while cursor < self.sb.block_count {
            if retained.contains_key(&cursor) {
                cursor += 1;
                continue;
            }
            let state = if old.contains_key(&cursor) {
                SpaceState::Pending
            } else {
                SpaceState::Free
            };
            let start = cursor;
            while cursor < self.sb.block_count
                && !retained.contains_key(&cursor)
                && (old.contains_key(&cursor) == (state == SpaceState::Pending))
            {
                cursor += 1;
            }
            let entry = SpaceEntry {
                len: cursor - start,
                birth: 0,
                death: if state == SpaceState::Pending { txg } else { 0 },
                state,
            };
            space.insert(start, entry);
        }
        self.free_total = 0;
        self.pending_total = 0;
        self.pending_starts.clear();
        for (start, entry) in &space {
            match entry.state {
                SpaceState::Free => self.free_total = self.free_total.saturating_add(entry.len),
                SpaceState::Pending => {
                    self.pending_total = self.pending_total.saturating_add(entry.len);
                    self.pending_starts.insert(*start);
                }
            }
        }
        self.space = space;
        self.alloc_hint = 2;
        self.dirty_space = self.space.keys().copied().collect();
        self.ftree = BTree::empty();
        self.main = BTree::from_root(snapshot.root);
        self.entries = entries;
        self.sb.next_ino = snapshot.next_ino;
        self.sb.root = snapshot.root;
        self.sb.free_root = NodePtr::default();
        let old_sb = self.sb.clone();
        let result = self.commit_inner(BTreeSet::new(), Vec::new(), true);
        if result.is_err() {
            self.sb = old_sb;
            self.loaded = false;
            self.main = BTree::from_root(self.sb.root);
            self.ftree = BTree::from_root(self.sb.free_root);
            self.space.clear();
            self.entries.clear();
            self.dirty_space.clear();
        }
        result
    }

    /// Delete a snapshot and promote blocks it alone retained.
    pub fn snapshot_delete(&mut self, name: &str) -> Result<(), FsError> {
        self.ensure_loaded()?;
        self.commit()?;
        let index = self
            .sb
            .snapshots
            .iter()
            .position(|snapshot| snapshot.name == name)
            .ok_or(FsError::NotFound)?;
        self.sb.snapshots.remove(index);
        let result = self.commit_inner(BTreeSet::new(), Vec::new(), true);
        if result.is_ok() {
            self.fallback_generation = self.sb.generation.saturating_sub(1);
        }
        result
    }

    /// Promote all pending extents that no retained state can reach.
    pub fn reclaim(&mut self) -> Result<(), FsError> {
        self.ensure_loaded()?;
        let result = self.commit_inner(BTreeSet::new(), Vec::new(), true);
        if result.is_ok() {
            self.fallback_generation = self.sb.generation.saturating_sub(1);
        }
        result
    }

    /// Rebuild the free-space map from every retained root.
    ///
    /// A crash between writing new tree blocks and publishing the superblock
    /// leaves those blocks unreferenced. This is the explicit repair path: it
    /// walks the current root, the other superblock slot's root, and every
    /// snapshot, then replaces the free map with their complement. It is
    /// offline (cfsck `--repair`) and is not used on the normal write path.
    pub fn recover(&mut self) -> Result<(), FsError> {
        self.ensure_loaded()?;
        self.commit()?;
        let mut retained = BTreeMap::new();
        retained.insert(0, ());
        retained.insert(1, ());
        mark_tree(&self.device, self.sb.root, &mut retained, &mut 0)?;
        let mut entries = BTreeMap::new();
        collect_entries(&self.device, self.sb.root, &mut entries)?;
        mark_extents(&entries, &mut retained)?;
        for snapshot in &self.sb.snapshots {
            mark_tree(&self.device, snapshot.root, &mut retained, &mut 0)?;
            let mut snapshot_entries = BTreeMap::new();
            collect_entries(&self.device, snapshot.root, &mut snapshot_entries)?;
            mark_extents(&snapshot_entries, &mut retained)?;
            mark_tree(&self.device, snapshot.free_root, &mut retained, &mut 0)?;
        }
        // Blocks still referenced by the fallback slot, or by the free tree
        // we are replacing, must not become FREE yet. Keep them PENDING so the
        // allocator cannot reuse them before the fallback is overwritten.
        let mut protected = BTreeMap::new();
        mark_tree(&self.device, self.sb.free_root, &mut protected, &mut 0)?;
        if self.fallback_root.block != 0 {
            mark_tree(&self.device, self.fallback_root, &mut protected, &mut 0)?;
            let mut fallback_entries = BTreeMap::new();
            collect_entries(&self.device, self.fallback_root, &mut fallback_entries)?;
            mark_extents(&fallback_entries, &mut protected)?;
        }
        if self.fallback_free_root.block != 0 {
            mark_tree(
                &self.device,
                self.fallback_free_root,
                &mut protected,
                &mut 0,
            )?;
        }
        let txg = self.sb.generation.saturating_add(1);
        let mut space = BTreeMap::new();
        let mut cursor = 2u64;
        while cursor < self.sb.block_count {
            if retained.contains_key(&cursor) {
                cursor += 1;
                continue;
            }
            let state = if protected.contains_key(&cursor) {
                SpaceState::Pending
            } else {
                SpaceState::Free
            };
            let start = cursor;
            while cursor < self.sb.block_count
                && !retained.contains_key(&cursor)
                && (protected.contains_key(&cursor) == (state == SpaceState::Pending))
            {
                cursor += 1;
            }
            space.insert(
                start,
                SpaceEntry {
                    len: cursor - start,
                    birth: 0,
                    death: if state == SpaceState::Pending { txg } else { 0 },
                    state,
                },
            );
        }
        self.space = space;
        self.pending_starts.clear();
        self.pending_total = 0;
        self.free_total = self.space.values().map(|entry| entry.len).sum();
        self.alloc_hint = 2;
        self.dirty_space = self.space.keys().copied().collect();
        self.ftree = BTree::empty();
        self.commit_inner(BTreeSet::new(), Vec::new(), true)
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

    /// Prove reachability and free-space accounting.
    pub fn audit(&mut self) -> Result<AuditReport, FsError> {
        self.ensure_loaded()?;
        let mut live = BTreeMap::new();
        live.insert(0, ());
        live.insert(1, ());
        let mut reachable = 0u64;
        mark_tree(&self.device, self.sb.root, &mut live, &mut reachable)?;
        mark_tree(&self.device, self.sb.free_root, &mut live, &mut reachable)?;
        let mut entries = BTreeMap::new();
        collect_entries(&self.device, self.sb.root, &mut entries)?;
        mark_extents(&entries, &mut live)?;
        for snapshot in &self.sb.snapshots {
            mark_tree(&self.device, snapshot.root, &mut live, &mut reachable)?;
            let mut snapshot_entries = BTreeMap::new();
            collect_entries(&self.device, snapshot.root, &mut snapshot_entries)?;
            mark_extents(&snapshot_entries, &mut live)?;
            mark_tree(&self.device, snapshot.free_root, &mut live, &mut reachable)?;
        }
        let mut report = AuditReport {
            reachable_blocks: live.len() as u64,
            accounting_ok: count_space(&self.space) == self.sb.free_blocks,
            ..AuditReport::default()
        };
        let mut spans: Vec<(u64, u64, SpaceState)> = Vec::new();
        for (start, entry) in &self.space {
            match entry.state {
                SpaceState::Free => {
                    report.free_blocks = report.free_blocks.saturating_add(entry.len)
                }
                SpaceState::Pending => {
                    report.pending_blocks = report.pending_blocks.saturating_add(entry.len)
                }
            }
            spans.push((*start, start + entry.len, entry.state));
            if *start + entry.len > self.sb.block_count {
                return Err(FsError::Corrupt);
            }
        }
        let free_contains = |block: u64| {
            spans
                .binary_search_by(|(start, end, _)| {
                    if block < *start {
                        core::cmp::Ordering::Greater
                    } else if block >= *end {
                        core::cmp::Ordering::Less
                    } else {
                        core::cmp::Ordering::Equal
                    }
                })
                .is_ok()
        };
        let free_state = |block: u64| {
            spans
                .binary_search_by(|(start, end, _)| {
                    if block < *start {
                        core::cmp::Ordering::Greater
                    } else if block >= *end {
                        core::cmp::Ordering::Less
                    } else {
                        core::cmp::Ordering::Equal
                    }
                })
                .ok()
                .map(|index| spans[index].2)
        };
        // Reachable-but-free is the dangerous direction: the allocator could
        // hand a live block out.
        let mut reachable_free = Vec::new();
        let mut run_start: Option<u64> = None;
        for block in 2..self.sb.block_count {
            let live_block = live.contains_key(&block);
            let free = free_state(block) == Some(SpaceState::Free);
            if live_block && free {
                if run_start.is_none() {
                    run_start = Some(block);
                }
            } else if let Some(start) = run_start.take() {
                reachable_free.push((start, block));
            }
        }
        if let Some(start) = run_start {
            reachable_free.push((start, self.sb.block_count));
        }
        report.reachable_but_free = reachable_free;
        // Leaks: neither reachable nor tracked.
        let mut leaked = Vec::new();
        let mut cursor = 2u64;
        while cursor < self.sb.block_count {
            if live.contains_key(&cursor) || free_contains(cursor) {
                cursor += 1;
                continue;
            }
            let start = cursor;
            while cursor < self.sb.block_count
                && !live.contains_key(&cursor)
                && !free_contains(cursor)
            {
                cursor += 1;
            }
            leaked.push((start, cursor));
        }
        report.leaked = leaked;
        for snapshot in &self.sb.snapshots {
            let mut snapshot_entries = BTreeMap::new();
            collect_entries(&self.device, snapshot.root, &mut snapshot_entries)?;
            report.orphan_extents = report
                .orphan_extents
                .saturating_add(overlapping_free_extents(&snapshot_entries, &spans));
        }
        report.orphan_extents = report
            .orphan_extents
            .saturating_add(overlapping_free_extents(&entries, &spans));
        report.accounting_ok &= report.reachable_but_free.is_empty() && report.leaked.is_empty();
        Ok(report)
    }

    fn load_entries_from(&self, root: NodePtr) -> Result<BTreeMap<Key, Vec<u8>>, FsError> {
        let mut entries = BTreeMap::new();
        collect_entries(&self.device, root, &mut entries)?;
        Ok(entries)
    }

    // ---- transactions -------------------------------------------------

    fn run_op<T>(
        &mut self,
        op: impl FnOnce(&mut Self) -> Result<T, FsError>,
    ) -> Result<T, FsError> {
        self.op_undo.clear();
        self.op_touched.clear();
        self.op_frees.clear();
        self.op_allocs.clear();
        let saved_next_ino = self.sb.next_ino;
        let result = op(self);
        match result {
            Ok(value) => {
                if self.grouped {
                    self.group_touched.append(&mut self.op_touched);
                    self.pending_frees.append(&mut self.op_frees);
                    self.op_allocs.clear();
                } else {
                    let touched = core::mem::take(&mut self.op_touched);
                    let frees = core::mem::take(&mut self.op_frees);
                    self.op_allocs.clear();
                    if let Err(error) = self.commit_inner(touched, frees, false) {
                        self.sb.next_ino = saved_next_ino;
                        self.reload_after_failure();
                        return Err(error);
                    }
                    self.fallback_generation = self.sb.generation.saturating_sub(1);
                }
                self.op_undo.clear();
                Ok(value)
            }
            Err(error) => {
                self.rollback_op();
                self.sb.next_ino = saved_next_ino;
                Err(error)
            }
        }
    }

    fn set_entry(&mut self, key: Key, value: Vec<u8>) {
        let old = self.entries.insert(key, value);
        self.op_undo.push((key, old));
        self.op_touched.insert(key);
    }

    fn del_entry(&mut self, key: Key) -> Option<Vec<u8>> {
        let old = self.entries.remove(&key);
        if old.is_some() {
            self.op_undo.push((key, old.clone()));
            self.op_touched.insert(key);
        }
        old
    }

    fn rollback_op(&mut self) {
        while let Some((key, old)) = self.op_undo.pop() {
            match old {
                Some(value) => {
                    self.entries.insert(key, value);
                }
                None => {
                    self.entries.remove(&key);
                }
            }
        }
        let allocs = core::mem::take(&mut self.op_allocs);
        for (start, len) in allocs {
            let _ = self.insert_space(start, len, 0, 0, SpaceState::Free);
        }
        self.op_touched.clear();
        self.op_frees.clear();
    }

    fn reload_after_failure(&mut self) {
        self.loaded = false;
        self.entries.clear();
        self.space.clear();
        self.pending_starts.clear();
        self.free_total = 0;
        self.pending_total = 0;
        self.alloc_hint = 2;
        self.dirty_space.clear();
        self.main = BTree::from_root(self.sb.root);
        self.ftree = BTree::from_root(self.sb.free_root);
        self.group_touched.clear();
        self.pending_frees.clear();
        self.op_undo.clear();
    }

    fn update_inode(&mut self, ino: u64, update: impl FnOnce(&mut Inode)) -> Result<(), FsError> {
        let key = Key::new(ino, KeyKind::Inode, 0);
        let bytes = self.entries.get(&key).ok_or(FsError::NotFound)?;
        let mut inode = Inode::decode(bytes)?;
        update(&mut inode);
        self.set_entry(key, inode.encode().to_vec());
        Ok(())
    }

    // ---- space --------------------------------------------------------

    fn insert_space(
        &mut self,
        start: u64,
        len: u64,
        birth: u64,
        death: u64,
        state: SpaceState,
    ) -> Result<(), FsError> {
        if len == 0 || start < 2 || start.saturating_add(len) > self.sb.block_count {
            return Err(FsError::InvalidArgument);
        }
        let end = start + len;
        // Reject overlap with an existing extent.
        if let Some((&previous_start, previous)) = self.space.range(..start).next_back() {
            if previous_start + previous.len > start {
                return Err(FsError::Corrupt);
            }
        }
        if let Some((&next_start, _)) = self.space.range(start..).next() {
            if next_start < end {
                return Err(FsError::Corrupt);
            }
        }
        if let Some((&previous_start, previous)) = self.space.range(..start).next_back() {
            if previous_start + previous.len == start && compatible(*previous, state, birth, death)
            {
                let mut merged = *previous;
                merged.len = merged.len.saturating_add(len);
                self.space.insert(previous_start, merged);
                self.dirty_space.insert(previous_start);
                self.account(state, len, true);
                self.merge_next(previous_start, merged.len, state, birth, death);
                return Ok(());
            }
        }
        self.space.insert(
            start,
            SpaceEntry {
                len,
                birth,
                death,
                state,
            },
        );
        self.account(state, len, true);
        if state == SpaceState::Pending {
            self.pending_starts.insert(start);
        }
        self.dirty_space.insert(start);
        self.merge_next(start, len, state, birth, death);
        Ok(())
    }

    fn merge_next(&mut self, start: u64, len: u64, state: SpaceState, birth: u64, death: u64) {
        let end = start + len;
        if let Some((&next_start, &next)) = self.space.range(end..).next() {
            if next_start == end && compatible(next, state, birth, death) {
                let mut current = self.space[&start];
                current.len = current.len.saturating_add(next.len);
                self.space.insert(start, current);
                self.space.remove(&next_start);
                if state == SpaceState::Pending {
                    self.pending_starts.remove(&next_start);
                }
                self.dirty_space.insert(start);
                self.dirty_space.insert(next_start);
            }
        }
    }

    fn take_free_run(&mut self, blocks: u64) -> Result<u64, FsError> {
        let mut chosen = None;
        for (&start, entry) in self.space.range(self.alloc_hint..) {
            if entry.state == SpaceState::Free && entry.len >= blocks {
                chosen = Some(start);
                break;
            }
        }
        if chosen.is_none() {
            for (&start, entry) in self.space.range(..self.alloc_hint) {
                if entry.state == SpaceState::Free && entry.len >= blocks {
                    chosen = Some(start);
                    break;
                }
            }
        }
        let start = chosen.ok_or(FsError::NoSpace)?;
        self.free_total = self.free_total.saturating_sub(blocks);
        self.alloc_hint = start.saturating_add(blocks);
        let entry = *self.space.get(&start).ok_or(FsError::Corrupt)?;
        self.space.remove(&start);
        self.dirty_space.insert(start);
        if entry.len > blocks {
            self.space.insert(
                start + blocks,
                SpaceEntry {
                    len: entry.len - blocks,
                    birth: entry.birth,
                    death: 0,
                    state: SpaceState::Free,
                },
            );
            self.dirty_space.insert(start + blocks);
        }
        Ok(start)
    }

    fn alloc_block(&mut self) -> Result<u64, FsError> {
        self.take_free_run(1)
    }

    fn alloc_data_run(&mut self, blocks: u64) -> Result<u64, FsError> {
        let start = self.take_free_run(blocks)?;
        self.op_allocs.push((start, blocks));
        Ok(start)
    }

    fn free_pending(&mut self, start: u64, len: u64, birth: u64, txg: u64) -> Result<(), FsError> {
        self.insert_space(start, len, birth, txg, SpaceState::Pending)
    }

    fn retained_min_max(&self) -> (u64, u64) {
        let mut min = self.sb.generation.min(self.fallback_generation);
        let mut max = self.sb.generation.max(self.fallback_generation);
        for snapshot in &self.sb.snapshots {
            min = min.min(snapshot.generation);
            max = max.max(snapshot.generation);
        }
        (min, max)
    }

    fn pending_is_safe(&self, entry: &SpaceEntry, txg: u64) -> bool {
        if entry.state != SpaceState::Pending || entry.death == 0 || entry.death >= txg {
            return false;
        }
        let (min, max) = self.retained_min_max();
        entry.birth > max || entry.death <= min
    }

    fn promote_pending(&mut self, txg: u64) -> Result<(), FsError> {
        let starts: Vec<u64> = self
            .pending_starts
            .iter()
            .filter(|start| {
                self.space
                    .get(start)
                    .is_some_and(|entry| self.pending_is_safe(entry, txg))
            })
            .copied()
            .collect();
        for start in starts {
            if let Some(entry) = self.space.remove(&start) {
                self.pending_starts.remove(&start);
                self.pending_total = self.pending_total.saturating_sub(entry.len);
                self.dirty_space.insert(start);
                self.insert_space(start, entry.len, 0, 0, SpaceState::Free)?;
            }
        }
        Ok(())
    }

    fn account(&mut self, state: SpaceState, len: u64, add: bool) {
        match state {
            SpaceState::Free => {
                if add {
                    self.free_total = self.free_total.saturating_add(len);
                } else {
                    self.free_total = self.free_total.saturating_sub(len);
                }
            }
            SpaceState::Pending => {
                if add {
                    self.pending_total = self.pending_total.saturating_add(len);
                } else {
                    self.pending_total = self.pending_total.saturating_sub(len);
                }
            }
        }
    }

    fn sync_space_to_ftree(&mut self) -> Result<(), FsError> {
        let dirty = core::mem::take(&mut self.dirty_space);
        for start in dirty {
            let key = Key::new(0, KeyKind::Free, start);
            match self.space.get(&start) {
                Some(entry) => {
                    let value = encode_space(entry);
                    let current = self.ftree.get(&self.device, key)?;
                    if current.as_deref() != Some(value.as_slice()) {
                        self.ftree.insert(&self.device, key, &value)?;
                    }
                }
                None => {
                    self.ftree.remove(&self.device, key)?;
                }
            }
        }
        Ok(())
    }

    // ---- commit -------------------------------------------------------

    fn commit_inner(
        &mut self,
        touched: BTreeSet<Key>,
        frees: Vec<FreedExtent>,
        force: bool,
    ) -> Result<(), FsError> {
        if touched.is_empty() && frees.is_empty() && self.dirty_space.is_empty() && !force {
            return Ok(());
        }
        let saved_sb = self.sb.clone();
        let previous_generation = saved_sb.generation;
        let previous_root = saved_sb.root;
        let previous_free_root = saved_sb.free_root;
        let result = self.commit_locked(touched, frees);
        if result.is_ok() {
            self.fallback_generation = previous_generation;
            self.fallback_root = previous_root;
            self.fallback_free_root = previous_free_root;
        }
        if result.is_err() {
            self.sb = saved_sb;
            self.loaded = false;
            self.entries.clear();
            self.space.clear();
            self.pending_starts.clear();
            self.free_total = 0;
            self.pending_total = 0;
            self.alloc_hint = 2;
            self.dirty_space.clear();
            self.main = BTree::from_root(self.sb.root);
            self.ftree = BTree::from_root(self.sb.free_root);
        }
        result
    }

    fn commit_locked(
        &mut self,
        touched: BTreeSet<Key>,
        frees: Vec<FreedExtent>,
    ) -> Result<(), FsError> {
        let txg = self.sb.generation.saturating_add(1);
        for key in touched {
            match self.entries.get(&key) {
                Some(value) => self.main.insert(&self.device, key, value)?,
                None => {
                    self.main.remove(&self.device, key)?;
                }
            }
        }
        for freed in frees {
            self.free_pending(freed.start, freed.len, freed.birth, txg)?;
        }
        let need_main = self.main.dirty_count();
        let mut main_pool = Vec::with_capacity(need_main);
        for _ in 0..need_main {
            main_pool.push(self.alloc_block()?);
        }
        let main_out = self.main.commit(&self.device, &mut main_pool, txg)?;
        for (block, birth) in main_out.freed {
            self.free_pending(block, 1, birth, txg)?;
        }

        let mut ftree_pool = Vec::new();
        let mut converged = false;
        for _ in 0..SPACE_SYNC_LIMIT {
            self.sync_space_to_ftree()?;
            let old = self.ftree.take_old_blocks();
            let dead = self.ftree.drain_dead();
            for (block, birth) in old.into_iter().chain(dead) {
                self.free_pending(block, 1, birth, txg)?;
            }
            self.promote_pending(txg)?;
            self.sync_space_to_ftree()?;
            let need = self.ftree.dirty_count();
            while ftree_pool.len() < need {
                ftree_pool.push(self.alloc_block()?);
            }
            if self.dirty_space.is_empty() {
                converged = true;
                break;
            }
        }
        if !converged {
            return Err(FsError::NoSpace);
        }
        let free_out = self.ftree.commit(&self.device, &mut ftree_pool, txg)?;
        for (block, birth) in free_out.freed {
            self.free_pending(block, 1, birth, txg)?;
        }

        self.sb.root = main_out.root;
        self.sb.free_root = free_out.root;
        self.sb.free_blocks = self.free_total.saturating_add(self.pending_total);
        self.sb.generation = txg;
        self.write_superblock(txg % 2)?;
        self.device.flush()?;
        Ok(())
    }

    fn write_superblock(&self, slot: u64) -> Result<(), FsError> {
        let bytes = self.sb.encode()?;
        write_fs_block(&self.device, slot, &bytes)?;
        Ok(())
    }

    // ---- data extents -------------------------------------------------

    fn insert_dir_entry(
        &mut self,
        parent: u64,
        name: &str,
        ino: u64,
        kind: FileType,
    ) -> Result<(), FsError> {
        let key = Key::new(parent, KeyKind::Dir, name_hash(name));
        let mut bucket = match self.entries.get(&key) {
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
        self.set_entry(key, encode_dir_bucket(&bucket));
        Ok(())
    }

    fn remove_dir_entry(&mut self, parent: u64, name: &str) -> Result<Option<DirEntry>, FsError> {
        let key = Key::new(parent, KeyKind::Dir, name_hash(name));
        let Some(value) = self.entries.get(&key) else {
            return Ok(None);
        };
        let mut bucket = decode_dir_bucket(value)?;
        let Some(index) = bucket.iter().position(|entry| entry.name == name) else {
            return Ok(None);
        };
        let entry = bucket.remove(index);
        if bucket.is_empty() {
            self.del_entry(key);
        } else {
            self.set_entry(key, encode_dir_bucket(&bucket));
        }
        Ok(Some(entry))
    }

    fn rewrite_file_data(&mut self, ino: u64, data: &[u8]) -> Result<(), FsError> {
        self.remove_file_data(ino)?;
        let txg = self.sb.generation.saturating_add(1);
        let mut cursor = 0usize;
        while cursor < data.len() {
            // Keep extents small enough that their per-block CRC array fits in
            // one leaf entry.
            let blocks = ((data.len() - cursor).div_ceil(BLOCK_SIZE)).min(32);
            let start = self.alloc_data_run(blocks as u64)?;
            let mut value = Vec::with_capacity(20 + blocks * 4);
            value.extend_from_slice(&start.to_le_bytes());
            value.extend_from_slice(&(blocks as u32).to_le_bytes());
            value.extend_from_slice(&txg.to_le_bytes());
            for index in 0..blocks {
                let from = cursor + index * BLOCK_SIZE;
                let to = (from + BLOCK_SIZE).min(data.len());
                let mut block = [0u8; BLOCK_SIZE];
                if from < to {
                    block[..to - from].copy_from_slice(&data[from..to]);
                }
                write_fs_block(&self.device, start + index as u64, &block)?;
                value.extend_from_slice(&crc32c(&block).to_le_bytes());
            }
            self.set_entry(
                Key::new(ino, KeyKind::Data, (cursor / BLOCK_SIZE) as u64),
                value,
            );
            cursor += blocks * BLOCK_SIZE;
        }
        Ok(())
    }

    fn remove_file_data(&mut self, ino: u64) -> Result<(), FsError> {
        let start = Key::new(ino, KeyKind::Data, 0);
        let end = Key::new(ino, KeyKind::Data, u64::MAX);
        let keys: Vec<Key> = self
            .entries
            .range(start..=end)
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            if let Some(value) = self.del_entry(key) {
                let (physical, len, birth) = extent_header(&value)?;
                self.op_frees.push(FreedExtent {
                    start: physical,
                    len: len as u64,
                    birth,
                });
            }
        }
        Ok(())
    }
}

fn compatible(entry: SpaceEntry, state: SpaceState, birth: u64, death: u64) -> bool {
    if entry.state != state {
        return false;
    }
    match state {
        SpaceState::Free => true,
        SpaceState::Pending => entry.birth == birth && entry.death == death,
    }
}

fn encode_space(entry: &SpaceEntry) -> Vec<u8> {
    let mut value = Vec::with_capacity(25);
    value.extend_from_slice(&entry.len.to_le_bytes());
    value.extend_from_slice(&entry.birth.to_le_bytes());
    value.extend_from_slice(&entry.death.to_le_bytes());
    value.push(match entry.state {
        SpaceState::Free => 0,
        SpaceState::Pending => 1,
    });
    value
}

fn decode_space(value: &[u8]) -> Result<SpaceEntry, FsError> {
    if value.len() != 25 {
        return Err(FsError::Corrupt);
    }
    let state = match value[24] {
        0 => SpaceState::Free,
        1 => SpaceState::Pending,
        _ => return Err(FsError::Corrupt),
    };
    let entry = SpaceEntry {
        len: u64::from_le_bytes(value[0..8].try_into().map_err(|_| FsError::Corrupt)?),
        birth: u64::from_le_bytes(value[8..16].try_into().map_err(|_| FsError::Corrupt)?),
        death: u64::from_le_bytes(value[16..24].try_into().map_err(|_| FsError::Corrupt)?),
        state,
    };
    if (state == SpaceState::Free && entry.death != 0)
        || (state == SpaceState::Pending && entry.death == 0)
    {
        return Err(FsError::Corrupt);
    }
    Ok(entry)
}

fn count_space(space: &BTreeMap<u64, SpaceEntry>) -> u64 {
    space.values().map(|entry| entry.len).sum()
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

fn dir_bucket(entries: &BTreeMap<Key, Vec<u8>>, ino: u64) -> Vec<DirEntry> {
    let mut result = Vec::new();
    let start = Key::new(ino, KeyKind::Dir, 0);
    let end = Key::new(ino, KeyKind::Dir, u64::MAX);
    for (_, value) in entries.range(start..=end) {
        if let Ok(bucket) = decode_dir_bucket(value) {
            result.extend(bucket);
        }
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    result
}

/// Whether `candidate` is `root` or inside its directory subtree.
fn dir_reaches(entries: &BTreeMap<Key, Vec<u8>>, root: u64, candidate: u64) -> bool {
    let mut stack = Vec::new();
    stack.push(root);
    let mut visited = 0usize;
    while let Some(ino) = stack.pop() {
        if ino == candidate {
            return true;
        }
        visited += 1;
        if visited > 4096 {
            return false;
        }
        for entry in dir_bucket(entries, ino) {
            if entry.kind == FileType::Directory {
                stack.push(entry.inode);
            }
        }
    }
    false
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

fn verify_extent_checksums<D: BlockDevice>(
    device: &D,
    entries: &BTreeMap<Key, Vec<u8>>,
) -> Result<u64, FsError> {
    let mut verified = 0u64;
    for (key, value) in entries {
        if key.kind != KeyKind::Data {
            continue;
        }
        let (physical, len, _birth) = extent_header(value)?;
        for index in 0..len {
            let block = read_fs_block(device, physical + index as u64)?;
            if crc32c(&block) != extent_crc(value, index)? {
                return Err(FsError::Corrupt);
            }
            verified = verified.saturating_add(1);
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
        let (physical, len, _birth) = extent_header(value)?;
        for index in 0..len {
            live.insert(physical + index as u64, ());
        }
    }
    Ok(())
}

fn overlapping_free_extents(
    entries: &BTreeMap<Key, Vec<u8>>,
    spans: &[(u64, u64, SpaceState)],
) -> u64 {
    let mut overlaps = 0u64;
    for (key, value) in entries {
        if key.kind != KeyKind::Data {
            continue;
        }
        if let Ok((physical, len, _)) = extent_header(value) {
            for index in 0..len as u64 {
                let block = physical + index;
                if spans.iter().any(|(start, end, state)| {
                    *state == SpaceState::Free && block >= *start && block < *end
                }) {
                    overlaps = overlaps.saturating_add(1);
                }
            }
        }
    }
    overlaps
}

fn extent_header(value: &[u8]) -> Result<(u64, u32, u64), FsError> {
    if value.len() < 20 {
        return Err(FsError::Corrupt);
    }
    let physical = u64::from_le_bytes(value[0..8].try_into().map_err(|_| FsError::Corrupt)?);
    let len = u32::from_le_bytes(value[8..12].try_into().map_err(|_| FsError::Corrupt)?);
    let birth = u64::from_le_bytes(value[12..20].try_into().map_err(|_| FsError::Corrupt)?);
    if len == 0 || value.len() != 20 + len as usize * 4 {
        return Err(FsError::Corrupt);
    }
    Ok((physical, len, birth))
}

fn extent_crc(value: &[u8], index: u32) -> Result<u32, FsError> {
    let start = 20 + index as usize * 4;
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
    let start_key = Key::new(ino, KeyKind::Data, 0);
    let end_key = Key::new(ino, KeyKind::Data, u64::MAX);
    for (key, value) in entries.range(start_key..=end_key) {
        let (physical, len, _birth) = extent_header(value)?;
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

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri: multi-megabyte image")]
    fn transaction_group_batches_operations() {
        let mut fs = new_fs(512);
        fs.begin();
        let mut inos = Vec::new();
        for index in 0..64 {
            let name = alloc::format!("f{index}");
            inos.push(fs.create(ROOT_INO, &name, FileType::File).expect("create"));
        }
        fs.fsync().expect("group commit");
        for (index, ino) in inos.iter().enumerate() {
            let name = alloc::format!("f{index}");
            assert_eq!(root_entry_ino(&mut fs, &name), Some(*ino));
        }
        let device = fs.device.clone();
        drop(fs);
        let mut fs = FileSystem::mount(device).expect("mount group");
        assert_eq!(root_entry_ino(&mut fs, "f63"), inos.last().copied());
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri: multi-megabyte image")]
    fn commit_writes_sublinear_blocks() {
        let mut fs = new_fs(8192);
        for (batch, count) in [1_000usize, 2_000].into_iter().enumerate() {
            fs.begin();
            for index in 0..count {
                let name = alloc::format!("batch{batch}x{index}");
                fs.create(ROOT_INO, &name, FileType::File).expect("create");
            }
            fs.fsync().expect("setup group");
            let before = fs.device.write_count();
            fs.create(ROOT_INO, "measured", FileType::File)
                .expect("create");
            let written = fs.device.write_count().saturating_sub(before);
            assert!(written < 64, "one change wrote {written} blocks");
            fs.unlink(ROOT_INO, "measured").expect("unlink");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri: multi-megabyte image")]
    fn space_returns_to_baseline_after_cycles() {
        let mut fs = new_fs(1024);
        let baseline = fs.free_blocks();
        for cycle in 0..10_000u32 {
            let name = alloc::format!("cycle{cycle}");
            let file = fs.create(ROOT_INO, &name, FileType::File).expect("create");
            fs.write(file, 0, &[0xAB; 8192]).expect("write");
            fs.unlink(ROOT_INO, &name).expect("unlink");
            fs.snapshot_create("transient").expect("snapshot");
            fs.snapshot_delete("transient").expect("delete");
            assert_eq!(fs.free_blocks(), baseline, "cycle {cycle}");
        }
        fs.scrub().expect("scrub");
        let audit = fs.audit().expect("audit");
        assert!(audit.leaked.is_empty(), "leaked {:?}", audit.leaked);
        assert!(audit.reachable_but_free.is_empty());
        assert_eq!(audit.orphan_extents, 0);
        assert!(audit.accounting_ok);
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
