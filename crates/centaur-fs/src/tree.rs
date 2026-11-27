//! On-disk B+tree nodes, keys, and the Merkle child checksums.
//!
//! Nodes are rebuilt from a sorted in-memory map on each commit. This is still
//! a real B+tree on disk (internal routing nodes and chained values in leaves),
//! but the writer does not need a complex in-place split/merge path: the old
//! tree is immutable and every commit builds a fresh root. Snapshots retain
//! old roots, so rebuilds are safe.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use centaur_block::BlockDevice;

use crate::{crc32c, write_fs_block, FsError, BLOCK_SIZE};

const NODE_MAGIC: &[u8; 4] = b"CFSN";
const HEADER_LEN: usize = 16;
const KEY_LEN: usize = 24;
const INTERNAL_ENTRY_LEN: usize = KEY_LEN + 8 + 4;

/// The kind of a B+tree entry.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyKind {
    /// Inode metadata record.
    Inode = 0,
    /// File data extent.
    Data = 1,
    /// Directory-name bucket.
    Dir = 2,
    /// Free-space extent.
    Free = 3,
}

impl KeyKind {
    fn from_byte(byte: u8) -> Result<Self, FsError> {
        match byte {
            0 => Ok(Self::Inode),
            1 => Ok(Self::Data),
            2 => Ok(Self::Dir),
            3 => Ok(Self::Free),
            _ => Err(FsError::Corrupt),
        }
    }
}

/// A filesystem tree key: `(inode, kind, offset)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    /// Inode number (zero for free-space entries).
    pub inode: u64,
    /// Entry kind.
    pub kind: KeyKind,
    /// Meaning depends on `kind` (see the design document).
    pub offset: u64,
}

impl Key {
    /// Build a key.
    pub const fn new(inode: u64, kind: KeyKind, offset: u64) -> Self {
        Self {
            inode,
            kind,
            offset,
        }
    }

    fn encode(self) -> [u8; KEY_LEN] {
        let mut bytes = [0u8; KEY_LEN];
        bytes[0..8].copy_from_slice(&self.inode.to_le_bytes());
        bytes[8] = self.kind as u8;
        bytes[16..24].copy_from_slice(&self.offset.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, FsError> {
        if bytes.len() < KEY_LEN {
            return Err(FsError::Corrupt);
        }
        Ok(Self {
            inode: u64::from_le_bytes(bytes[0..8].try_into().map_err(|_| FsError::Corrupt)?),
            kind: KeyKind::from_byte(bytes[8])?,
            offset: u64::from_le_bytes(bytes[16..24].try_into().map_err(|_| FsError::Corrupt)?),
        })
    }
}

/// A verified pointer to a tree block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodePtr {
    /// Physical 4 KiB block number.
    pub block: u64,
    /// CRC32C of the child block.
    pub crc: u32,
}

/// A block allocator used while building a new tree.
pub trait Allocator {
    /// Allocate one 4 KiB block.
    fn allocate(&mut self) -> Result<u64, FsError>;
}

/// Build a fresh B+tree from sorted entries and return `(root, used_blocks)`.
pub fn build_tree<D: BlockDevice>(
    device: &D,
    entries: &BTreeMap<Key, Vec<u8>>,
    allocator: &mut impl Allocator,
) -> Result<(NodePtr, Vec<u64>), FsError> {
    let mut used = Vec::new();
    let mut leaves: Vec<(Key, NodePtr)> = Vec::new();

    let mut block = [0u8; BLOCK_SIZE];
    let mut count = 0usize;
    let mut cursor = HEADER_LEN;
    let mut first_key = Key::new(0, KeyKind::Inode, 0);
    let mut have_leaf = false;

    for (key, value) in entries {
        if value.len() > u16::MAX as usize {
            return Err(FsError::InvalidArgument);
        }
        let needed = KEY_LEN + 2 + value.len();
        if cursor + needed > BLOCK_SIZE {
            if have_leaf {
                finish_leaf(
                    device,
                    &mut block,
                    count,
                    &mut used,
                    &mut leaves,
                    first_key,
                    allocator,
                )?;
                block = [0u8; BLOCK_SIZE];
                cursor = HEADER_LEN;
                count = 0;
            }
            if HEADER_LEN + needed > BLOCK_SIZE {
                return Err(FsError::InvalidArgument);
            }
        }
        if count == 0 {
            first_key = *key;
            have_leaf = true;
        }
        block[cursor..cursor + KEY_LEN].copy_from_slice(&key.encode());
        cursor += KEY_LEN;
        let length = value.len() as u16;
        block[cursor..cursor + 2].copy_from_slice(&length.to_le_bytes());
        cursor += 2;
        block[cursor..cursor + value.len()].copy_from_slice(value);
        cursor += value.len();
        count += 1;
    }
    if count > 0 || leaves.is_empty() {
        finish_leaf(
            device,
            &mut block,
            count,
            &mut used,
            &mut leaves,
            first_key,
            allocator,
        )?;
    }

    let mut children = leaves;
    let mut level = 1u16;
    while children.len() > 1 {
        let mut parents: Vec<(Key, NodePtr)> = Vec::new();
        let mut block = [0u8; BLOCK_SIZE];
        let mut count = 0usize;
        let mut cursor = HEADER_LEN;
        let mut first_key = Key::new(0, KeyKind::Inode, 0);
        for (key, ptr) in children {
            if cursor + INTERNAL_ENTRY_LEN > BLOCK_SIZE {
                let parent = finish_internal(
                    device, &mut block, count, &mut used, first_key, level, allocator,
                )?;
                parents.push((first_key, parent));
                block = [0u8; BLOCK_SIZE];
                cursor = HEADER_LEN;
                count = 0;
            }
            if count == 0 {
                first_key = key;
            }
            block[cursor..cursor + KEY_LEN].copy_from_slice(&key.encode());
            cursor += KEY_LEN;
            block[cursor..cursor + 8].copy_from_slice(&ptr.block.to_le_bytes());
            cursor += 8;
            block[cursor..cursor + 4].copy_from_slice(&ptr.crc.to_le_bytes());
            cursor += 4;
            count += 1;
        }
        if count > 0 {
            let parent = finish_internal(
                device, &mut block, count, &mut used, first_key, level, allocator,
            )?;
            parents.push((first_key, parent));
        }
        children = parents;
        level = level.saturating_add(1);
    }
    let root = children.pop().map(|(_, ptr)| ptr).ok_or(FsError::Corrupt)?;
    Ok((root, used))
}

fn finish_leaf<D: BlockDevice>(
    device: &D,
    block: &mut [u8; BLOCK_SIZE],
    count: usize,
    used: &mut Vec<u64>,
    leaves: &mut Vec<(Key, NodePtr)>,
    first_key: Key,
    allocator: &mut impl Allocator,
) -> Result<(), FsError> {
    write_header(block, 0, count)?;
    let ptr = write_node(device, block, used, allocator)?;
    leaves.push((first_key, ptr));
    Ok(())
}

fn finish_internal<D: BlockDevice>(
    device: &D,
    block: &mut [u8; BLOCK_SIZE],
    count: usize,
    used: &mut Vec<u64>,
    _first_key: Key,
    level: u16,
    allocator: &mut impl Allocator,
) -> Result<NodePtr, FsError> {
    write_header(block, level, count)?;
    write_node(device, block, used, allocator)
}

fn write_header(block: &mut [u8; BLOCK_SIZE], level: u16, count: usize) -> Result<(), FsError> {
    if count > u16::MAX as usize {
        return Err(FsError::InvalidArgument);
    }
    block[0..4].copy_from_slice(NODE_MAGIC);
    block[4..6].copy_from_slice(&level.to_le_bytes());
    block[6..8].copy_from_slice(&(count as u16).to_le_bytes());
    Ok(())
}

fn write_node<D: BlockDevice>(
    device: &D,
    block: &[u8; BLOCK_SIZE],
    used: &mut Vec<u64>,
    allocator: &mut impl Allocator,
) -> Result<NodePtr, FsError> {
    let physical = allocator.allocate()?;
    write_fs_block(device, physical, block)?;
    used.push(physical);
    Ok(NodePtr {
        block: physical,
        crc: crc32c(block),
    })
}

/// Read a block and verify it against the Merkle parent pointer.
pub fn read_block_verified<D: BlockDevice>(device: &D, ptr: NodePtr) -> Result<Vec<u8>, FsError> {
    if ptr.block < 2 {
        return Err(FsError::Corrupt);
    }
    let block = crate::read_fs_block(device, ptr.block)?;
    if crc32c(&block) != ptr.crc {
        return Err(FsError::Corrupt);
    }
    Ok(block)
}

/// Walk a tree, verify every child CRC, and insert each visited block number.
pub fn mark_tree<D: BlockDevice>(
    device: &D,
    root: NodePtr,
    live: &mut BTreeMap<u64, ()>,
    count: &mut u64,
) -> Result<u64, FsError> {
    mark_tree_depth(device, root, live, count, 0)
}

fn mark_tree_depth<D: BlockDevice>(
    device: &D,
    root: NodePtr,
    live: &mut BTreeMap<u64, ()>,
    count: &mut u64,
    depth: u32,
) -> Result<u64, FsError> {
    if depth > 64 {
        return Err(FsError::Corrupt);
    }
    if root.block == 0 {
        return Ok(*count);
    }
    if live.contains_key(&root.block) {
        return Ok(*count);
    }
    let block = read_block_verified(device, root)?;
    live.insert(root.block, ());
    *count += 1;
    let level = u16::from_le_bytes(block[4..6].try_into().map_err(|_| FsError::Corrupt)?);
    let entries =
        u16::from_le_bytes(block[6..8].try_into().map_err(|_| FsError::Corrupt)?) as usize;
    if level == 0 {
        // Still walk the entries once to catch structural damage.
        let _ = parse_leaf(&block, entries)?;
        return Ok(*count);
    }
    let mut cursor = HEADER_LEN;
    for _ in 0..entries {
        if cursor + INTERNAL_ENTRY_LEN > BLOCK_SIZE {
            return Err(FsError::Corrupt);
        }
        let _key = Key::decode(&block[cursor..cursor + KEY_LEN])?;
        let child = u64::from_le_bytes(
            block[cursor + KEY_LEN..cursor + KEY_LEN + 8]
                .try_into()
                .map_err(|_| FsError::Corrupt)?,
        );
        let crc = u32::from_le_bytes(
            block[cursor + KEY_LEN + 8..cursor + INTERNAL_ENTRY_LEN]
                .try_into()
                .map_err(|_| FsError::Corrupt)?,
        );
        cursor += INTERNAL_ENTRY_LEN;
        mark_tree_depth(
            device,
            NodePtr { block: child, crc },
            live,
            count,
            depth + 1,
        )?;
    }
    Ok(*count)
}

/// Collect every leaf entry from a tree, verifying checksums and bounds.
pub fn collect_entries<D: BlockDevice>(
    device: &D,
    root: NodePtr,
    out: &mut BTreeMap<Key, Vec<u8>>,
) -> Result<(), FsError> {
    let mut visited = BTreeMap::new();
    collect_node(device, root, out, &mut visited, 0)
}

fn collect_node<D: BlockDevice>(
    device: &D,
    ptr: NodePtr,
    out: &mut BTreeMap<Key, Vec<u8>>,
    visited: &mut BTreeMap<u64, ()>,
    depth: u32,
) -> Result<(), FsError> {
    if depth > 64 {
        return Err(FsError::Corrupt);
    }
    if ptr.block == 0 || visited.contains_key(&ptr.block) {
        return Ok(());
    }
    visited.insert(ptr.block, ());
    let block = read_block_verified(device, ptr)?;
    let level = u16::from_le_bytes(block[4..6].try_into().map_err(|_| FsError::Corrupt)?);
    let count = u16::from_le_bytes(block[6..8].try_into().map_err(|_| FsError::Corrupt)?) as usize;
    if level == 0 {
        for (key, value) in parse_leaf(&block, count)? {
            out.insert(key, value);
        }
        return Ok(());
    }
    let mut cursor = HEADER_LEN;
    for _ in 0..count {
        if cursor + INTERNAL_ENTRY_LEN > BLOCK_SIZE {
            return Err(FsError::Corrupt);
        }
        let _key = Key::decode(&block[cursor..cursor + KEY_LEN])?;
        let child = u64::from_le_bytes(
            block[cursor + KEY_LEN..cursor + KEY_LEN + 8]
                .try_into()
                .map_err(|_| FsError::Corrupt)?,
        );
        let crc = u32::from_le_bytes(
            block[cursor + KEY_LEN + 8..cursor + INTERNAL_ENTRY_LEN]
                .try_into()
                .map_err(|_| FsError::Corrupt)?,
        );
        cursor += INTERNAL_ENTRY_LEN;
        collect_node(
            device,
            NodePtr { block: child, crc },
            out,
            visited,
            depth + 1,
        )?;
    }
    Ok(())
}

fn parse_leaf(block: &[u8], count: usize) -> Result<Vec<(Key, Vec<u8>)>, FsError> {
    let mut cursor = HEADER_LEN;
    let mut entries = Vec::with_capacity(count);
    let mut previous: Option<Key> = None;
    for _ in 0..count {
        if cursor + KEY_LEN + 2 > BLOCK_SIZE {
            return Err(FsError::Corrupt);
        }
        let key = Key::decode(&block[cursor..cursor + KEY_LEN])?;
        if previous.is_some_and(|previous| previous >= key) {
            return Err(FsError::Corrupt);
        }
        previous = Some(key);
        cursor += KEY_LEN;
        let length = u16::from_le_bytes(
            block[cursor..cursor + 2]
                .try_into()
                .map_err(|_| FsError::Corrupt)?,
        ) as usize;
        cursor += 2;
        if cursor + length > BLOCK_SIZE {
            return Err(FsError::Corrupt);
        }
        entries.push((key, block[cursor..cursor + length].to_vec()));
        cursor += length;
    }
    Ok(entries)
}
