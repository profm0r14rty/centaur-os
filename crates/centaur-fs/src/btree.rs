//! Incremental copy-on-write B+tree used by CentaurFS v2.
//!
//! The committed tree lives on disk. The writer keeps a lazy, node-granular
//! working copy: a node is loaded only when a path reaches it, and a mutation
//! makes the nodes on that path private without copying their children. At
//! commit the dirty nodes are written bottom-up to new blocks, and the old
//! blocks are handed to the space tracker with the transaction generation as
//! their death generation.
//!
//! The invariants are:
//!
//! - a clean node still points at its committed block and is never modified;
//! - a dirty node has no block pointer and a recorded `(old_block, old_birth)`;
//! - a parent entry's key is the first key of its child subtree at the time
//!   the parent was written. Insert, remove, split, merge, and rebalance repair
//!   the lower bound for every child they touch on the way back up;
//! - a non-root node underflows below one quarter of a block and is merged or
//!   rebalanced by its parent;
//! - the root collapses when it is an internal node with one child or an empty
//!   leaf.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use centaur_block::BlockDevice;

use crate::tree::{read_block_verified, Key, NodePtr};
use crate::{crc32c, write_fs_block, FsError, BLOCK_SIZE};

pub(crate) const NODE_MAGIC: &[u8; 4] = b"CFSN";
pub(crate) const HEADER_LEN: usize = 24;
pub(crate) const KEY_LEN: usize = 24;
pub(crate) const INTERNAL_ENTRY_LEN: usize = KEY_LEN + 8 + 4;
const UNDERFLOW_BYTES: usize = BLOCK_SIZE / 4;

#[derive(Clone)]
enum Entry {
    Leaf(Key, Vec<u8>),
    Branch(Key, u64),
}

impl Entry {
    fn key(&self) -> Key {
        match self {
            Entry::Leaf(key, _) | Entry::Branch(key, _) => *key,
        }
    }

    fn len(&self) -> usize {
        match self {
            Entry::Leaf(_, value) => KEY_LEN + 2 + value.len(),
            Entry::Branch(..) => INTERNAL_ENTRY_LEN,
        }
    }
}

struct Node {
    ptr: Option<NodePtr>,
    birth: u64,
    level: u16,
    entries: Vec<Entry>,
    loaded: bool,
    dirty: bool,
    old: Option<(u64, u64)>,
}

/// The result of committing a tree.
pub(crate) struct CommitOutcome {
    /// New root pointer (`block == 0` for an empty tree).
    pub root: NodePtr,
    /// Blocks that became unreachable with their birth generations.
    pub freed: Vec<(u64, u64)>,
}

/// A lazy copy-on-write B+tree.
pub(crate) struct BTree {
    nodes: BTreeMap<u64, Node>,
    block_ids: BTreeMap<u64, u64>,
    root: Option<u64>,
    next_id: u64,
    /// Blocks discarded during mutation, to be freed at commit.
    dead: Vec<(u64, u64)>,
}

impl BTree {
    /// A tree whose committed root is `root`.
    pub(crate) fn from_root(root: NodePtr) -> Self {
        if root.block == 0 {
            return Self::empty();
        }
        let mut tree = Self {
            nodes: BTreeMap::new(),
            block_ids: BTreeMap::new(),
            root: Some(0),
            next_id: 1,
            dead: Vec::new(),
        };
        tree.nodes.insert(
            0,
            Node {
                ptr: Some(root),
                birth: 0,
                level: 0,
                entries: Vec::new(),
                loaded: false,
                dirty: false,
                old: None,
            },
        );
        tree.block_ids.insert(root.block, 0);
        tree
    }

    /// An empty tree.
    pub(crate) fn empty() -> Self {
        Self {
            nodes: BTreeMap::new(),
            block_ids: BTreeMap::new(),
            root: None,
            next_id: 0,
            dead: Vec::new(),
        }
    }

    fn load<D: BlockDevice>(&mut self, device: &D, id: u64) -> Result<(), FsError> {
        if self.nodes.get(&id).map(Node::is_loaded).unwrap_or(true) {
            return Ok(());
        }
        let ptr = self
            .nodes
            .get(&id)
            .and_then(|node| node.ptr)
            .ok_or(FsError::Corrupt)?;
        let block = read_block_verified(device, ptr)?;
        if block.get(0..4) != Some(NODE_MAGIC.as_slice()) {
            return Err(FsError::Corrupt);
        }
        let level = u16::from_le_bytes(block[4..6].try_into().map_err(|_| FsError::Corrupt)?);
        let count =
            u16::from_le_bytes(block[6..8].try_into().map_err(|_| FsError::Corrupt)?) as usize;
        let birth = u64::from_le_bytes(block[8..16].try_into().map_err(|_| FsError::Corrupt)?);
        let mut entries = Vec::new();
        let mut cursor = HEADER_LEN;
        if level == 0 {
            for _ in 0..count {
                if cursor + KEY_LEN + 2 > BLOCK_SIZE {
                    return Err(FsError::Corrupt);
                }
                let key = Key::decode(&block[cursor..cursor + KEY_LEN])?;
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
                entries.push(Entry::Leaf(key, block[cursor..cursor + length].to_vec()));
                cursor += length;
            }
        } else {
            for _ in 0..count {
                if cursor + INTERNAL_ENTRY_LEN > BLOCK_SIZE {
                    return Err(FsError::Corrupt);
                }
                let key = Key::decode(&block[cursor..cursor + KEY_LEN])?;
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
                let child_id = self.child_stub(child, crc);
                entries.push(Entry::Branch(key, child_id));
            }
        }
        let node = self.nodes.get_mut(&id).ok_or(FsError::Corrupt)?;
        node.level = level;
        node.birth = birth;
        node.entries = entries;
        node.loaded = true;
        Ok(())
    }

    fn child_stub(&mut self, block: u64, crc: u32) -> u64 {
        if let Some(&id) = self.block_ids.get(&block) {
            return id;
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.nodes.insert(
            id,
            Node {
                ptr: Some(NodePtr { block, crc }),
                birth: 0,
                level: 0,
                entries: Vec::new(),
                loaded: false,
                dirty: false,
                old: None,
            },
        );
        self.block_ids.insert(block, id);
        id
    }

    fn ensure_private<D: BlockDevice>(&mut self, device: &D, id: u64) -> Result<(), FsError> {
        self.load(device, id)?;
        let node = self.nodes.get(&id).ok_or(FsError::Corrupt)?;
        if node.dirty {
            return Ok(());
        }
        let ptr = node.ptr;
        let birth = node.birth;
        if let Some(pointer) = ptr {
            self.block_ids.remove(&pointer.block);
        }
        let node = self.nodes.get_mut(&id).ok_or(FsError::Corrupt)?;
        node.old = ptr.map(|pointer| (pointer.block, birth));
        node.dirty = true;
        node.ptr = None;
        node.birth = 0;
        Ok(())
    }

    fn new_node(&mut self, level: u16, entries: Vec<Entry>) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.nodes.insert(
            id,
            Node {
                ptr: None,
                birth: 0,
                level,
                entries,
                loaded: true,
                dirty: true,
                old: None,
            },
        );
        id
    }

    fn first_key_of<D: BlockDevice>(&mut self, device: &D, id: u64) -> Result<Key, FsError> {
        self.load(device, id)?;
        self.nodes
            .get(&id)
            .and_then(|node| node.entries.first())
            .map(Entry::key)
            .ok_or(FsError::Corrupt)
    }

    fn child_index(&self, id: u64, key: Key) -> usize {
        let entries = match self.nodes.get(&id) {
            Some(node) => &node.entries,
            None => return 0,
        };
        let position = entries.partition_point(|entry| entry.key() <= key);
        position.saturating_sub(1)
    }

    /// Look up a key.
    pub(crate) fn get<D: BlockDevice>(
        &mut self,
        device: &D,
        key: Key,
    ) -> Result<Option<Vec<u8>>, FsError> {
        let Some(root) = self.root else {
            return Ok(None);
        };
        let mut id = root;
        loop {
            self.load(device, id)?;
            let node = self.nodes.get(&id).ok_or(FsError::Corrupt)?;
            if node.level == 0 {
                return Ok(node.entries.iter().find_map(|entry| match entry {
                    Entry::Leaf(candidate, value) if *candidate == key => Some(value.clone()),
                    _ => None,
                }));
            }
            let next = match node.entries.get(self.child_index(id, key)) {
                Some(Entry::Branch(_, child)) => *child,
                _ => return Err(FsError::Corrupt),
            };
            id = next;
        }
    }

    /// Insert or replace `key`.
    pub(crate) fn insert<D: BlockDevice>(
        &mut self,
        device: &D,
        key: Key,
        value: &[u8],
    ) -> Result<(), FsError> {
        let Some(root) = self.root else {
            let node = self.new_node(0, alloc::vec![Entry::Leaf(key, value.to_vec())]);
            self.root = Some(node);
            return Ok(());
        };
        if let Some((separator, right)) = self.insert_rec(device, root, key, value)? {
            let left_key = self.first_key_of(device, root)?;
            let node = self.new_node(
                0,
                alloc::vec![
                    Entry::Branch(left_key, root),
                    Entry::Branch(separator, right),
                ],
            );
            // The new root is one level above its children.
            let level = self.nodes.get(&root).map(|node| node.level).unwrap_or(0);
            if let Some(node) = self.nodes.get_mut(&node) {
                node.level = level.saturating_add(1);
            }
            self.root = Some(node);
        }
        Ok(())
    }

    fn insert_rec<D: BlockDevice>(
        &mut self,
        device: &D,
        id: u64,
        key: Key,
        value: &[u8],
    ) -> Result<Option<(Key, u64)>, FsError> {
        self.ensure_private(device, id)?;
        let level = self.nodes.get(&id).map(|node| node.level).unwrap_or(0);
        if level == 0 {
            let overflow = {
                let entries = &mut self.nodes.get_mut(&id).ok_or(FsError::Corrupt)?.entries;
                match entries.binary_search_by(|entry| entry.key().cmp(&key)) {
                    Ok(index) => match &mut entries[index] {
                        Entry::Leaf(_, current) => *current = value.to_vec(),
                        Entry::Branch(..) => return Err(FsError::Corrupt),
                    },
                    Err(index) => entries.insert(index, Entry::Leaf(key, value.to_vec())),
                }
                leaf_used(entries) > BLOCK_SIZE
            };
            if !overflow {
                return Ok(None);
            }
            let right_entries = {
                let entries = &mut self.nodes.get_mut(&id).ok_or(FsError::Corrupt)?.entries;
                if entries.len() < 2 {
                    return Err(FsError::InvalidArgument);
                }
                split_leaf(entries)
            };
            let separator = right_entries
                .first()
                .map(Entry::key)
                .ok_or(FsError::Corrupt)?;
            let right = self.new_node(0, right_entries);
            return Ok(Some((separator, right)));
        }
        let index = self.child_index(id, key);
        let child = match self.nodes.get(&id).and_then(|node| node.entries.get(index)) {
            Some(Entry::Branch(_, child)) => *child,
            _ => return Err(FsError::Corrupt),
        };
        let split = self.insert_rec(device, child, key, value)?;
        let first = self.first_key_of(device, child)?;
        {
            let entries = &mut self.nodes.get_mut(&id).ok_or(FsError::Corrupt)?.entries;
            match entries.get_mut(index) {
                Some(Entry::Branch(candidate, _)) => *candidate = first,
                _ => return Err(FsError::Corrupt),
            }
            if let Some((separator, right)) = split {
                entries.insert(index + 1, Entry::Branch(separator, right));
            }
        }
        if internal_used(self.nodes.get(&id).map_or(0, |node| node.entries.len())) <= BLOCK_SIZE {
            return Ok(None);
        }
        let right_entries = {
            let entries = &mut self.nodes.get_mut(&id).ok_or(FsError::Corrupt)?.entries;
            if entries.len() < 2 {
                return Err(FsError::InvalidArgument);
            }
            split_internal(entries)
        };
        let separator = right_entries
            .first()
            .map(Entry::key)
            .ok_or(FsError::Corrupt)?;
        let right = self.new_node(level, right_entries);
        Ok(Some((separator, right)))
    }

    /// Remove `key`, returning whether it existed.
    pub(crate) fn remove<D: BlockDevice>(&mut self, device: &D, key: Key) -> Result<bool, FsError> {
        let Some(root) = self.root else {
            return Ok(false);
        };
        let removed = self.remove_rec(device, root, key)?;
        if removed {
            self.fix_root(device)?;
        }
        Ok(removed)
    }

    fn remove_rec<D: BlockDevice>(
        &mut self,
        device: &D,
        id: u64,
        key: Key,
    ) -> Result<bool, FsError> {
        self.ensure_private(device, id)?;
        let level = self.nodes.get(&id).map(|node| node.level).unwrap_or(0);
        if level == 0 {
            let entries = &mut self.nodes.get_mut(&id).ok_or(FsError::Corrupt)?.entries;
            let position = entries.partition_point(|entry| entry.key() < key);
            if position < entries.len() && entries[position].key() == key {
                entries.remove(position);
                return Ok(true);
            }
            return Ok(false);
        }
        let index = self.child_index(id, key);
        let child = match self.nodes.get(&id).and_then(|node| node.entries.get(index)) {
            Some(Entry::Branch(_, child)) => *child,
            _ => return Err(FsError::Corrupt),
        };
        if !self.remove_rec(device, child, key)? {
            return Ok(false);
        }
        let first = self.first_key_of(device, child)?;
        {
            let entries = &mut self.nodes.get_mut(&id).ok_or(FsError::Corrupt)?.entries;
            match entries.get_mut(index) {
                Some(Entry::Branch(candidate, _)) => *candidate = first,
                _ => return Err(FsError::Corrupt),
            }
        }
        if self.underflows(child) {
            self.rebalance(device, id, index)?;
        }
        Ok(true)
    }

    fn underflows(&self, id: u64) -> bool {
        let Some(node) = self.nodes.get(&id) else {
            return false;
        };
        let used = if node.level == 0 {
            leaf_used(&node.entries)
        } else {
            internal_used(node.entries.len())
        };
        used < UNDERFLOW_BYTES
    }

    fn rebalance<D: BlockDevice>(
        &mut self,
        device: &D,
        parent: u64,
        index: usize,
    ) -> Result<(), FsError> {
        let child = match self
            .nodes
            .get(&parent)
            .and_then(|node| node.entries.get(index))
        {
            Some(Entry::Branch(_, child)) => *child,
            _ => return Ok(()),
        };
        if !self.underflows(child) {
            return Ok(());
        }
        let length = self.nodes.get(&parent).map_or(0, |node| node.entries.len());
        if index + 1 < length {
            let sibling = match self
                .nodes
                .get(&parent)
                .and_then(|node| node.entries.get(index + 1))
            {
                Some(Entry::Branch(_, sibling)) => *sibling,
                _ => return Ok(()),
            };
            self.ensure_private(device, sibling)?;
            if self.combined_fits(child, sibling) {
                let moved = {
                    let node = self.nodes.get_mut(&sibling).ok_or(FsError::Corrupt)?;
                    core::mem::take(&mut node.entries)
                };
                self.nodes
                    .get_mut(&child)
                    .ok_or(FsError::Corrupt)?
                    .entries
                    .extend(moved);
                self.nodes
                    .get_mut(&parent)
                    .ok_or(FsError::Corrupt)?
                    .entries
                    .remove(index + 1);
                self.discard(sibling);
                return Ok(());
            }
            let moved = {
                let node = self.nodes.get_mut(&sibling).ok_or(FsError::Corrupt)?;
                if node.entries.is_empty() {
                    None
                } else {
                    Some(node.entries.remove(0))
                }
            };
            if let Some(entry) = moved {
                self.nodes
                    .get_mut(&child)
                    .ok_or(FsError::Corrupt)?
                    .entries
                    .push(entry);
            }
            let first = self.first_key_of(device, sibling)?;
            if let Some(Entry::Branch(candidate, _)) = self
                .nodes
                .get_mut(&parent)
                .and_then(|node| node.entries.get_mut(index + 1))
            {
                *candidate = first;
            }
            return Ok(());
        }
        if index > 0 {
            let sibling = match self
                .nodes
                .get(&parent)
                .and_then(|node| node.entries.get(index - 1))
            {
                Some(Entry::Branch(_, sibling)) => *sibling,
                _ => return Ok(()),
            };
            self.ensure_private(device, sibling)?;
            if self.combined_fits(sibling, child) {
                let moved = {
                    let node = self.nodes.get_mut(&child).ok_or(FsError::Corrupt)?;
                    core::mem::take(&mut node.entries)
                };
                self.nodes
                    .get_mut(&sibling)
                    .ok_or(FsError::Corrupt)?
                    .entries
                    .extend(moved);
                self.nodes
                    .get_mut(&parent)
                    .ok_or(FsError::Corrupt)?
                    .entries
                    .remove(index);
                self.discard(child);
                return Ok(());
            }
            let moved = {
                let node = self.nodes.get_mut(&sibling).ok_or(FsError::Corrupt)?;
                node.entries.pop()
            };
            if let Some(entry) = moved {
                self.nodes
                    .get_mut(&child)
                    .ok_or(FsError::Corrupt)?
                    .entries
                    .insert(0, entry);
            }
            let first = self.first_key_of(device, child)?;
            if let Some(Entry::Branch(candidate, _)) = self
                .nodes
                .get_mut(&parent)
                .and_then(|node| node.entries.get_mut(index))
            {
                *candidate = first;
            }
        }
        Ok(())
    }

    fn combined_fits(&self, left: u64, right: u64) -> bool {
        let (Some(left), Some(right)) = (self.nodes.get(&left), self.nodes.get(&right)) else {
            return false;
        };
        let used = if left.level == 0 {
            leaf_used(&left.entries) + leaf_used(&right.entries) - HEADER_LEN
        } else {
            internal_used(left.entries.len()) + internal_used(right.entries.len())
        };
        used <= BLOCK_SIZE
    }

    fn discard(&mut self, id: u64) {
        if let Some(node) = self.nodes.remove(&id) {
            if let Some(pointer) = node.ptr {
                self.block_ids.remove(&pointer.block);
            }
            let block = node
                .old
                .or_else(|| node.ptr.map(|pointer| (pointer.block, node.birth)));
            if let Some(block) = block {
                self.dead.push(block);
            }
        }
    }

    fn fix_root<D: BlockDevice>(&mut self, device: &D) -> Result<(), FsError> {
        loop {
            let Some(root) = self.root else {
                return Ok(());
            };
            self.load(device, root)?;
            let (level, count) = match self.nodes.get(&root) {
                Some(node) => (node.level, node.entries.len()),
                None => return Ok(()),
            };
            if level > 0 && count == 1 {
                let child = match self.nodes.get(&root).and_then(|node| node.entries.first()) {
                    Some(Entry::Branch(_, child)) => *child,
                    _ => return Ok(()),
                };
                self.discard(root);
                self.root = Some(child);
                continue;
            }
            if level == 0 && count == 0 {
                self.discard(root);
                self.root = None;
                continue;
            }
            return Ok(());
        }
    }

    /// Number of dirty nodes reachable from the root.
    pub(crate) fn dirty_count(&self) -> usize {
        let Some(root) = self.root else {
            return 0;
        };
        let mut count = 0;
        self.count_dirty(root, &mut count);
        count
    }

    fn count_dirty(&self, id: u64, count: &mut usize) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        if !node.dirty {
            return;
        }
        *count += 1;
        for entry in &node.entries {
            if let Entry::Branch(_, child) = entry {
                self.count_dirty(*child, count);
            }
        }
    }

    /// Take the old blocks of every dirty node (clearing them so commit does
    /// not free them a second time).
    pub(crate) fn take_old_blocks(&mut self) -> Vec<(u64, u64)> {
        let Some(root) = self.root else {
            return Vec::new();
        };
        let mut out = Vec::new();
        self.take_old(root, &mut out);
        out
    }

    fn take_old(&mut self, id: u64, out: &mut Vec<(u64, u64)>) {
        let Some(node) = self.nodes.get_mut(&id) else {
            return;
        };
        if let Some(old) = node.old.take() {
            out.push(old);
        }
        let children: Vec<u64> = node
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Branch(_, child) => Some(*child),
                Entry::Leaf(..) => None,
            })
            .collect();
        for child in children {
            self.take_old(child, out);
        }
    }

    /// Take blocks discarded during mutation.
    pub(crate) fn drain_dead(&mut self) -> Vec<(u64, u64)> {
        core::mem::take(&mut self.dead)
    }

    /// Commit every dirty node, writing children before parents.
    pub(crate) fn commit<D: BlockDevice>(
        &mut self,
        device: &D,
        pool: &mut Vec<u64>,
        txg: u64,
    ) -> Result<CommitOutcome, FsError> {
        let mut freed = core::mem::take(&mut self.dead);
        let root = match self.root {
            Some(root) => self.write_node(device, root, pool, txg, &mut freed)?,
            None => NodePtr::default(),
        };
        Ok(CommitOutcome { root, freed })
    }

    fn write_node<D: BlockDevice>(
        &mut self,
        device: &D,
        id: u64,
        pool: &mut Vec<u64>,
        txg: u64,
        freed: &mut Vec<(u64, u64)>,
    ) -> Result<NodePtr, FsError> {
        let node = self.nodes.get(&id).ok_or(FsError::Corrupt)?;
        if !node.dirty {
            return node.ptr.ok_or(FsError::Corrupt);
        }
        let children: Vec<u64> = node
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Branch(_, child) => Some(*child),
                Entry::Leaf(..) => None,
            })
            .collect();
        let mut child_ptrs = Vec::with_capacity(children.len());
        for child in children {
            child_ptrs.push(self.write_node(device, child, pool, txg, freed)?);
        }
        let block = encode_node(
            self.nodes.get(&id).ok_or(FsError::Corrupt)?,
            &child_ptrs,
            txg,
        )?;
        let physical = pool.pop().ok_or(FsError::NoSpace)?;
        write_fs_block(device, physical, &block)?;
        let pointer = NodePtr {
            block: physical,
            crc: crc32c(&block),
        };
        {
            let node = self.nodes.get_mut(&id).ok_or(FsError::Corrupt)?;
            node.ptr = Some(pointer);
            node.birth = txg;
            node.dirty = false;
            node.loaded = true;
            if let Some(old) = node.old.take() {
                freed.push(old);
            }
        }
        self.block_ids.insert(physical, id);
        Ok(pointer)
    }

    /// Collect every leaf entry, loading the whole tree.
    pub(crate) fn collect_all<D: BlockDevice>(
        &mut self,
        device: &D,
    ) -> Result<BTreeMap<Key, Vec<u8>>, FsError> {
        let mut out = BTreeMap::new();
        if let Some(root) = self.root {
            self.collect_node(device, root, &mut out)?;
        }
        Ok(out)
    }

    fn collect_node<D: BlockDevice>(
        &mut self,
        device: &D,
        id: u64,
        out: &mut BTreeMap<Key, Vec<u8>>,
    ) -> Result<(), FsError> {
        self.load(device, id)?;
        let (level, entries) = match self.nodes.get(&id) {
            Some(node) => (node.level, node.entries.clone()),
            None => return Err(FsError::Corrupt),
        };
        if level == 0 {
            for entry in entries {
                if let Entry::Leaf(key, value) = entry {
                    out.insert(key, value);
                }
            }
            return Ok(());
        }
        for entry in entries {
            if let Entry::Branch(_, child) = entry {
                self.collect_node(device, child, out)?;
            }
        }
        Ok(())
    }

    /// Tree height in levels (0 for an empty tree, 1 for a leaf root).
    pub(crate) fn height<D: BlockDevice>(&mut self, device: &D) -> Result<u32, FsError> {
        let Some(root) = self.root else {
            return Ok(0);
        };
        let mut id = root;
        let mut levels = 0u32;
        loop {
            self.load(device, id)?;
            let node = self.nodes.get(&id).ok_or(FsError::Corrupt)?;
            levels = levels.saturating_add(1);
            if node.level == 0 {
                return Ok(levels);
            }
            id = match node.entries.first() {
                Some(Entry::Branch(_, child)) => *child,
                _ => return Ok(levels),
            };
        }
    }
}

impl Node {
    fn is_loaded(&self) -> bool {
        self.loaded
    }
}

fn leaf_used(entries: &[Entry]) -> usize {
    HEADER_LEN + entries.iter().map(Entry::len).sum::<usize>()
}

fn internal_used(count: usize) -> usize {
    HEADER_LEN + count.saturating_mul(INTERNAL_ENTRY_LEN)
}

fn split_leaf(entries: &mut Vec<Entry>) -> Vec<Entry> {
    let total = leaf_used(entries);
    let target = total / 2;
    let mut used = HEADER_LEN;
    let mut index = entries.len() / 2;
    for (position, entry) in entries.iter().enumerate() {
        used = used.saturating_add(entry.len());
        if used >= target {
            index = position + 1;
            break;
        }
    }
    let index = index.clamp(1, entries.len().saturating_sub(1));
    entries.split_off(index)
}

fn split_internal(entries: &mut Vec<Entry>) -> Vec<Entry> {
    let index = (entries.len() / 2).clamp(1, entries.len().saturating_sub(1));
    entries.split_off(index)
}

fn encode_node(node: &Node, child_ptrs: &[NodePtr], txg: u64) -> Result<[u8; BLOCK_SIZE], FsError> {
    if node.entries.len() > u16::MAX as usize {
        return Err(FsError::InvalidArgument);
    }
    let mut block = [0u8; BLOCK_SIZE];
    block[0..4].copy_from_slice(NODE_MAGIC);
    block[4..6].copy_from_slice(&node.level.to_le_bytes());
    block[6..8].copy_from_slice(&(node.entries.len() as u16).to_le_bytes());
    block[8..16].copy_from_slice(&txg.to_le_bytes());
    let mut cursor = HEADER_LEN;
    let mut child = 0usize;
    for entry in &node.entries {
        if cursor + KEY_LEN > BLOCK_SIZE {
            return Err(FsError::InvalidArgument);
        }
        block[cursor..cursor + KEY_LEN].copy_from_slice(&entry.key().encode());
        cursor += KEY_LEN;
        match entry {
            Entry::Leaf(_, value) => {
                if value.len() > u16::MAX as usize || cursor + 2 + value.len() > BLOCK_SIZE {
                    return Err(FsError::InvalidArgument);
                }
                block[cursor..cursor + 2].copy_from_slice(&(value.len() as u16).to_le_bytes());
                cursor += 2;
                block[cursor..cursor + value.len()].copy_from_slice(value);
                cursor += value.len();
            }
            Entry::Branch(_, _) => {
                let pointer = child_ptrs.get(child).copied().ok_or(FsError::Corrupt)?;
                child += 1;
                if cursor + 12 > BLOCK_SIZE {
                    return Err(FsError::InvalidArgument);
                }
                block[cursor..cursor + 8].copy_from_slice(&pointer.block.to_le_bytes());
                cursor += 8;
                block[cursor..cursor + 4].copy_from_slice(&pointer.crc.to_le_bytes());
                cursor += 4;
            }
        }
    }
    Ok(block)
}
