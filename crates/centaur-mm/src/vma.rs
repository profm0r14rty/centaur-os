//! Virtual memory areas.
//!
//! A [`VmaTree`] is a `BTreeMap` keyed by the start address. It owns the
//! bookkeeping, not the page tables: `map_anon` records a demand-zero range,
//! `map_phys` records a physical range, and `unmap`/`protect` split and merge
//! the tree. The kernel mirrors these ranges into a page table; host tests
//! exercise the split/merge/overlap logic on its own.
//!
//! Ranges are page-aligned and half-open (`start..end`). Adjacent VMAs merge
//! only when their permissions match and their kind is compatible (anonymous
//! with anonymous, physical with physically contiguous).

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::addr::{PhysAddr, VirtAddr, PAGE_SIZE, USER_SPACE_END};
use crate::paging::Permissions;

/// The bottom of the kernel's high canonical half.
pub const KERNEL_SPACE_START: u64 = 0xFFFF_8000_0000_0000;

/// Which address range a tree is allowed to describe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    /// Low canonical half, `0..USER_SPACE_END`.
    User,
    /// High canonical half.
    Kernel,
}

impl Space {
    /// Inclusive lower bound and exclusive upper bound.
    pub const fn bounds(self) -> (u64, u64) {
        match self {
            Space::User => (0, USER_SPACE_END),
            Space::Kernel => (KERNEL_SPACE_START, u64::MAX),
        }
    }
}

/// What backs a VMA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmaKind {
    /// No page is mapped until first touch; the fault handler supplies a zeroed
    /// frame.
    Anonymous,
    /// A range backed by a specific physical address.
    Physical(PhysAddr),
}

/// One virtual memory area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vma {
    /// First address.
    pub start: u64,
    /// Exclusive end.
    pub end: u64,
    /// Permission and cache policy for every page.
    pub permissions: Permissions,
    /// Backing kind.
    pub kind: VmaKind,
}

impl Vma {
    /// Length in bytes.
    pub const fn len(&self) -> u64 {
        self.end - self.start
    }

    /// Whether the range is empty.
    pub const fn is_empty(&self) -> bool {
        self.end <= self.start
    }

    /// Whether `address` lies inside this VMA.
    pub const fn contains(&self, address: u64) -> bool {
        address >= self.start && address < self.end
    }

    /// The physical address backing one byte, for `Physical` VMAs.
    pub const fn physical_at(&self, address: u64) -> Option<PhysAddr> {
        match self.kind {
            VmaKind::Physical(base) => {
                if self.contains(address) {
                    base.checked_add(address - self.start)
                } else {
                    None
                }
            }
            VmaKind::Anonymous => None,
        }
    }
}

/// Why a VMA operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmError {
    /// Zero length, unaligned, overflowing, or outside the space's bounds.
    InvalidRange,
    /// The range overlaps an existing VMA.
    Overlap,
    /// No VMA covers the requested range.
    NotMapped,
    /// Changing permissions would produce a writable+executable mapping.
    WriteExecute,
    /// The range is pinned (for example by a registered ring buffer).
    Busy,
}

/// A sorted collection of VMAs.
#[derive(Clone, Debug)]
pub struct VmaTree {
    map: BTreeMap<u64, Vma>,
    space: Space,
}

impl VmaTree {
    /// Create an empty tree for `space`.
    pub const fn new(space: Space) -> Self {
        Self {
            map: BTreeMap::new(),
            space,
        }
    }

    /// The address space this tree describes.
    pub const fn space(&self) -> Space {
        self.space
    }

    /// Number of VMAs.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the tree is empty.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Iterate in address order.
    pub fn iter(&self) -> impl Iterator<Item = &Vma> {
        self.map.values()
    }

    /// Find the VMA containing `address`.
    pub fn find(&self, address: u64) -> Option<Vma> {
        self.map
            .range(..=address)
            .next_back()
            .map(|(_, vma)| *vma)
            .filter(|vma| vma.contains(address))
    }

    /// Record a demand-zero range.
    pub fn map_anon(
        &mut self,
        start: VirtAddr,
        length: u64,
        permissions: Permissions,
    ) -> Result<(), VmError> {
        self.insert(start.get(), length, permissions, VmaKind::Anonymous)
    }

    /// Record a physically backed range.
    pub fn map_phys(
        &mut self,
        start: VirtAddr,
        physical: PhysAddr,
        length: u64,
        permissions: Permissions,
    ) -> Result<(), VmError> {
        physical.checked_add(length).ok_or(VmError::InvalidRange)?;
        if !physical.is_aligned_to(PAGE_SIZE) {
            return Err(VmError::InvalidRange);
        }
        self.insert(
            start.get(),
            length,
            permissions,
            VmaKind::Physical(physical),
        )
    }

    /// Remove `length` bytes starting at `start`, returning every removed VMA.
    pub fn unmap(&mut self, start: VirtAddr, length: u64) -> Result<Vec<Vma>, VmError> {
        let (start, end) = self.range(start, length)?;
        self.split_at(start)?;
        self.split_at(end)?;
        let keys: Vec<u64> = self.map.range(start..end).map(|(&key, _)| key).collect();
        if keys.is_empty() {
            return Err(VmError::NotMapped);
        }
        let mut removed = Vec::new();
        for key in keys {
            if let Some(vma) = self.map.remove(&key) {
                removed.push(vma);
            }
        }
        Ok(removed)
    }

    /// Change permissions for `length` bytes, returning the affected ranges.
    pub fn protect(
        &mut self,
        start: VirtAddr,
        length: u64,
        permissions: Permissions,
    ) -> Result<Vec<Vma>, VmError> {
        if permissions.is_write_execute() {
            return Err(VmError::WriteExecute);
        }
        let (start, end) = self.range(start, length)?;
        self.split_at(start)?;
        self.split_at(end)?;
        let keys: Vec<u64> = self.map.range(start..end).map(|(&key, _)| key).collect();
        if keys.is_empty() {
            return Err(VmError::NotMapped);
        }
        let mut affected = Vec::new();
        for key in keys {
            if let Some(vma) = self.map.get_mut(&key) {
                vma.permissions = permissions;
                affected.push(*vma);
            }
        }
        self.merge_all();
        Ok(affected)
    }

    fn insert(
        &mut self,
        start: u64,
        length: u64,
        permissions: Permissions,
        kind: VmaKind,
    ) -> Result<(), VmError> {
        if length == 0 {
            return Err(VmError::InvalidRange);
        }
        if permissions.is_write_execute() {
            return Err(VmError::WriteExecute);
        }
        if !start.is_multiple_of(PAGE_SIZE) || !length.is_multiple_of(PAGE_SIZE) {
            return Err(VmError::InvalidRange);
        }
        let end = start.checked_add(length).ok_or(VmError::InvalidRange)?;
        let (low, high) = self.space.bounds();
        if start < low || end > high {
            return Err(VmError::InvalidRange);
        }
        // Half-open ranges make the exclusive end safe for the user half, but
        // the kernel half's top address cannot be represented as an exclusive
        // end. Reject a range that reaches it.
        if self.space == Space::Kernel && end == u64::MAX {
            return Err(VmError::InvalidRange);
        }
        if VirtAddr::try_new(end).is_none() && end != high {
            return Err(VmError::InvalidRange);
        }
        if self.overlaps(start, end) {
            return Err(VmError::Overlap);
        }
        self.map.insert(
            start,
            Vma {
                start,
                end,
                permissions,
                kind,
            },
        );
        self.merge_all();
        Ok(())
    }

    fn overlaps(&self, start: u64, end: u64) -> bool {
        if let Some((_, previous)) = self.map.range(..=start).next_back() {
            if previous.end > start {
                return true;
            }
        }
        if let Some((&next_start, _)) = self.map.range(start..).next() {
            if next_start < end {
                return true;
            }
        }
        false
    }

    /// Split the VMA containing `address` at that address.
    fn split_at(&mut self, address: u64) -> Result<(), VmError> {
        let Some(vma) = self.find(address) else {
            return Ok(());
        };
        if vma.start == address || vma.end == address {
            return Ok(());
        }
        self.map.remove(&vma.start);
        let left = Vma {
            start: vma.start,
            end: address,
            permissions: vma.permissions,
            kind: vma.kind,
        };
        let right = Vma {
            start: address,
            end: vma.end,
            permissions: vma.permissions,
            kind: match vma.kind {
                VmaKind::Anonymous => VmaKind::Anonymous,
                VmaKind::Physical(base) => VmaKind::Physical(
                    base.checked_add(address - vma.start)
                        .ok_or(VmError::InvalidRange)?,
                ),
            },
        };
        self.map.insert(left.start, left);
        self.map.insert(right.start, right);
        Ok(())
    }

    fn merge_all(&mut self) {
        loop {
            let keys: Vec<u64> = self.map.keys().copied().collect();
            let mut merged = false;
            for pair in keys.windows(2) {
                let (left_key, right_key) = (pair[0], pair[1]);
                let Some(left) = self.map.get(&left_key).copied() else {
                    continue;
                };
                let Some(right) = self.map.get(&right_key).copied() else {
                    continue;
                };
                if left.end != right.start || left.permissions != right.permissions {
                    continue;
                }
                let compatible = match (left.kind, right.kind) {
                    (VmaKind::Anonymous, VmaKind::Anonymous) => true,
                    (VmaKind::Physical(a), VmaKind::Physical(b)) => {
                        a.checked_add(left.len()) == Some(b)
                    }
                    _ => false,
                };
                if compatible {
                    self.map.remove(&right_key);
                    if let Some(left) = self.map.get_mut(&left_key) {
                        left.end = right.end;
                    }
                    merged = true;
                    break;
                }
            }
            if !merged {
                break;
            }
        }
    }

    fn range(&self, start: VirtAddr, length: u64) -> Result<(u64, u64), VmError> {
        if length == 0 || !length.is_multiple_of(PAGE_SIZE) {
            return Err(VmError::InvalidRange);
        }
        if !start.get().is_multiple_of(PAGE_SIZE) {
            return Err(VmError::InvalidRange);
        }
        let end = start
            .get()
            .checked_add(length)
            .ok_or(VmError::InvalidRange)?;
        let (low, high) = self.space.bounds();
        if start.get() < low || end > high {
            return Err(VmError::InvalidRange);
        }
        Ok((start.get(), end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user() -> VmaTree {
        VmaTree::new(Space::User)
    }

    fn v(value: u64) -> VirtAddr {
        VirtAddr::try_new(value).unwrap()
    }

    #[test]
    fn adjacent_anonymous_vmas_merge() {
        let mut tree = user();
        tree.map_anon(v(0x10_0000), PAGE_SIZE, Permissions::user_read_write())
            .unwrap();
        tree.map_anon(
            v(0x10_0000 + PAGE_SIZE),
            PAGE_SIZE,
            Permissions::user_read_write(),
        )
        .unwrap();
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.find(0x10_0000).unwrap().end, 0x10_0000 + 2 * PAGE_SIZE);
    }

    #[test]
    fn different_permissions_do_not_merge() {
        let mut tree = user();
        tree.map_anon(v(0x10_0000), PAGE_SIZE, Permissions::user_read())
            .unwrap();
        tree.map_anon(
            v(0x10_0000 + PAGE_SIZE),
            PAGE_SIZE,
            Permissions::user_read_write(),
        )
        .unwrap();
        assert_eq!(tree.len(), 2);
    }

    #[test]
    fn overlap_is_rejected() {
        let mut tree = user();
        tree.map_anon(v(0x10_0000), 4 * PAGE_SIZE, Permissions::user_read_write())
            .unwrap();
        assert_eq!(
            tree.map_anon(
                v(0x10_0000 + PAGE_SIZE),
                PAGE_SIZE,
                Permissions::user_read()
            ),
            Err(VmError::Overlap)
        );
        assert_eq!(
            tree.map_anon(v(0x0F_F000), 2 * PAGE_SIZE, Permissions::user_read()),
            Err(VmError::Overlap)
        );
    }

    #[test]
    fn unmap_splits_the_middle() {
        let mut tree = user();
        tree.map_anon(v(0x10_0000), 8 * PAGE_SIZE, Permissions::user_read_write())
            .unwrap();
        let removed = tree
            .unmap(v(0x10_0000 + 2 * PAGE_SIZE), 2 * PAGE_SIZE)
            .unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(tree.len(), 2);
        assert_eq!(tree.find(0x10_0000).unwrap().end, 0x10_0000 + 2 * PAGE_SIZE);
        assert_eq!(
            tree.find(0x10_0000 + 4 * PAGE_SIZE).unwrap().start,
            0x10_0000 + 4 * PAGE_SIZE
        );
        assert_eq!(tree.unmap(v(0x20_0000), PAGE_SIZE), Err(VmError::NotMapped));
    }

    #[test]
    fn protect_splits_and_merges() {
        let mut tree = user();
        tree.map_anon(v(0x10_0000), 6 * PAGE_SIZE, Permissions::user_read_write())
            .unwrap();
        tree.protect(
            v(0x10_0000 + 2 * PAGE_SIZE),
            2 * PAGE_SIZE,
            Permissions::user_read(),
        )
        .unwrap();
        assert_eq!(tree.len(), 3);
        assert!(!tree
            .find(0x10_0000 + 2 * PAGE_SIZE)
            .unwrap()
            .permissions
            .is_writable());
        tree.protect(
            v(0x10_0000 + 2 * PAGE_SIZE),
            2 * PAGE_SIZE,
            Permissions::user_read_write(),
        )
        .unwrap();
        assert_eq!(tree.len(), 1);
    }

    #[test]
    fn physical_merge_requires_contiguity() {
        let mut tree = user();
        tree.map_phys(
            v(0x10_0000),
            PhysAddr::new(0x20_0000),
            PAGE_SIZE,
            Permissions::user_read_write(),
        )
        .unwrap();
        tree.map_phys(
            v(0x10_0000 + PAGE_SIZE),
            PhysAddr::new(0x20_1000),
            PAGE_SIZE,
            Permissions::user_read_write(),
        )
        .unwrap();
        assert_eq!(tree.len(), 1);
        tree.map_phys(
            v(0x10_0000 + 2 * PAGE_SIZE),
            PhysAddr::new(0x40_0000),
            PAGE_SIZE,
            Permissions::user_read_write(),
        )
        .unwrap();
        assert_eq!(tree.len(), 2);
    }

    #[test]
    fn bounds_and_alignment_are_enforced() {
        let mut tree = user();
        assert_eq!(
            tree.map_anon(v(0x1001), PAGE_SIZE, Permissions::user_read()),
            Err(VmError::InvalidRange)
        );
        assert_eq!(
            tree.map_anon(v(0x1000), PAGE_SIZE + 1, Permissions::user_read()),
            Err(VmError::InvalidRange)
        );
        assert_eq!(
            tree.map_anon(
                VirtAddr::new_unchecked(USER_SPACE_END),
                PAGE_SIZE,
                Permissions::user_read()
            ),
            Err(VmError::InvalidRange)
        );
        let mut kernel = VmaTree::new(Space::Kernel);
        assert_eq!(
            kernel.map_anon(v(0x1000), PAGE_SIZE, Permissions::kernel_data()),
            Err(VmError::InvalidRange)
        );
    }

    #[test]
    fn physical_at_tracks_the_offset() {
        let mut tree = user();
        tree.map_phys(
            v(0x10_0000),
            PhysAddr::new(0x20_0000),
            2 * PAGE_SIZE,
            Permissions::user_read_write(),
        )
        .unwrap();
        let vma = tree.find(0x10_0000 + PAGE_SIZE + 4).unwrap();
        assert_eq!(
            vma.physical_at(0x10_0000 + PAGE_SIZE + 4),
            Some(PhysAddr::new(0x20_1004))
        );
    }
}
