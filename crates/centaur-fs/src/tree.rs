//! On-disk tree keys, pointers, and the Merkle-checked disk walkers.
//!
//! The writer lives in [`crate::btree`]. This module is shared by the writer,
//! scrub, cfsck, and the fuzz target: it knows how to verify a pointer and walk
//! a committed tree without trusting any node.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use centaur_block::BlockDevice;

use crate::crc32c;
use crate::FsError;
use crate::BLOCK_SIZE;

pub(crate) const HEADER_LEN: usize = 24;
pub(crate) const KEY_LEN: usize = 24;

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

    pub(crate) fn encode(self) -> [u8; KEY_LEN] {
        let mut bytes = [0u8; KEY_LEN];
        bytes[0..8].copy_from_slice(&self.inode.to_le_bytes());
        bytes[8] = self.kind as u8;
        bytes[16..24].copy_from_slice(&self.offset.to_le_bytes());
        bytes
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, FsError> {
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
    *count = count.saturating_add(1);
    if block[0..4] != *b"CFSN" {
        return Err(FsError::Corrupt);
    }
    let level = u16::from_le_bytes(block[4..6].try_into().map_err(|_| FsError::Corrupt)?);
    let entries =
        u16::from_le_bytes(block[6..8].try_into().map_err(|_| FsError::Corrupt)?) as usize;
    if level == 0 {
        let _ = parse_leaf(&block, entries)?;
        return Ok(*count);
    }
    let mut cursor = HEADER_LEN;
    for _ in 0..entries {
        if cursor + KEY_LEN + 12 > BLOCK_SIZE {
            return Err(FsError::Corrupt);
        }
        let _key = Key::decode(&block[cursor..cursor + KEY_LEN])?;
        cursor += KEY_LEN;
        let child = u64::from_le_bytes(
            block[cursor..cursor + 8]
                .try_into()
                .map_err(|_| FsError::Corrupt)?,
        );
        cursor += 8;
        let crc = u32::from_le_bytes(
            block[cursor..cursor + 4]
                .try_into()
                .map_err(|_| FsError::Corrupt)?,
        );
        cursor += 4;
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
    if block[0..4] != *b"CFSN" {
        return Err(FsError::Corrupt);
    }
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
        if cursor + KEY_LEN + 12 > BLOCK_SIZE {
            return Err(FsError::Corrupt);
        }
        let _key = Key::decode(&block[cursor..cursor + KEY_LEN])?;
        cursor += KEY_LEN;
        let child = u64::from_le_bytes(
            block[cursor..cursor + 8]
                .try_into()
                .map_err(|_| FsError::Corrupt)?,
        );
        cursor += 8;
        let crc = u32::from_le_bytes(
            block[cursor..cursor + 4]
                .try_into()
                .map_err(|_| FsError::Corrupt)?,
        );
        cursor += 4;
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
