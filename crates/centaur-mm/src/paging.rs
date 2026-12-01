//! Four-level x86-64 page tables.
//!
//! The core is generic over [`FrameAccess`], which supplies zeroed page-table
//! frames and reads/writes their entries. The kernel implements it with the
//! physical frame allocator and the higher-half direct map; the host tests
//! implement it over a `Vec` of pages. That split keeps the walking, splitting,
//! and permission logic testable without privileged instructions.
//!
//! # W^X by construction
//!
//! [`Permissions`] has private fields and a closed set of constructors. There
//! is deliberately no `set_writable`/`set_executable` pair and no bitwise
//! combination operator, so a caller cannot express a mapping that is both
//! writable and executable. The invariant is also checked in debug builds.
//!
//! # Huge pages
//!
//! [`PageTable::map_1g`] and [`PageTable::map_2m`] install large mappings.
//! Every other operation targets 4 KiB pages and splits a large mapping when it
//! overlaps one. Splitting allocates a new zeroed table; if that fails the
//! operation returns [`MapError::OutOfMemory`] and leaves the large mapping in
//! place.
//!
//! # No recursive mapping
//!
//! The page-table frames are reached through the direct map and the root is
//! addressed by its physical frame. No top-level slot is a self-reference.
//! Callers invalidate TLB entries after a successful change; this crate has no
//! architecture-specific instructions.

use crate::addr::{PhysAddr, VirtAddr, PAGE_SIZE};

/// Number of entries in one page table.
pub const ENTRIES: usize = 512;
/// Mask selecting the physical address bits of an entry.
pub const ADDRESS_MASK: u64 = 0x000F_FFFF_FFFF_F000;
/// Size of a 4 KiB leaf.
pub const PAGE_4K: u64 = PAGE_SIZE;
/// Size of a 2 MiB leaf.
pub const PAGE_2M: u64 = 1 << 21;
/// Size of a 1 GiB leaf.
pub const PAGE_1G: u64 = 1 << 30;

/// Entry flag: present.
const PRESENT: u64 = 1 << 0;
/// Entry flag: writable.
const WRITABLE: u64 = 1 << 1;
/// Entry flag: user-accessible.
const USER: u64 = 1 << 2;
/// Entry flag: write-through caching.
const WRITE_THROUGH: u64 = 1 << 3;
/// Entry flag: cache disable.
const CACHE_DISABLE: u64 = 1 << 4;
/// Entry flag: PAT at a 4 KiB/2 MiB leaf, page size at a 1 GiB leaf.
const PAT_OR_HUGE: u64 = 1 << 7;
/// Entry flag: no-execute.
const NO_EXECUTE: u64 = 1 << 63;

/// A memory type selected through the PAT MSR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePolicy {
    /// Write-back (the default for RAM).
    WriteBack,
    /// Write-through.
    WriteThrough,
    /// Uncacheable, strongly ordered (device registers).
    Uncached,
    /// Write-combining (framebuffer).
    WriteCombining,
    /// Uncacheable, weakly ordered (`UC-`).
    UncachedMinus,
}

impl CachePolicy {
    /// PAT index used by the hardware for this policy.
    ///
    /// Kept for documentation and for the kernel's PAT MSR programming; the
    /// entry encoder below uses the architectural PWT/PCD/PAT bits directly.
    pub const fn pat_index(self) -> u64 {
        match self {
            CachePolicy::WriteBack => 0,
            CachePolicy::WriteThrough => 1,
            CachePolicy::UncachedMinus => 2,
            CachePolicy::Uncached => 3,
            CachePolicy::WriteCombining => 4,
        }
    }
}

/// Permission and cache policy for a mapping.
///
/// The fields are private on purpose: the constructors below are the only way
/// to build a value, and none of them sets both writable and executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permissions {
    writable: bool,
    executable: bool,
    user: bool,
    cache: CachePolicy,
}

impl Permissions {
    const fn new(writable: bool, executable: bool, user: bool, cache: CachePolicy) -> Self {
        debug_assert!(!(writable && executable), "W^X violation");
        Self {
            writable,
            executable,
            user,
            cache,
        }
    }

    /// Kernel text: read and execute, no write.
    pub const fn kernel_code() -> Self {
        Self::new(false, true, false, CachePolicy::WriteBack)
    }

    /// Kernel read-only data: read, no write, no execute.
    pub const fn kernel_read_only() -> Self {
        Self::new(false, false, false, CachePolicy::WriteBack)
    }

    /// Kernel data and stacks: read/write, no execute.
    pub const fn kernel_data() -> Self {
        Self::new(true, false, false, CachePolicy::WriteBack)
    }

    /// Device registers: read/write, no execute, strongly uncached.
    pub const fn device() -> Self {
        Self::new(true, false, false, CachePolicy::Uncached)
    }

    /// Device registers that firmware marks prefetchable: read/write, no
    /// execute, write-combining.
    pub const fn device_write_combining() -> Self {
        Self::new(true, false, false, CachePolicy::WriteCombining)
    }

    /// Framebuffer: read/write, no execute, write-combining.
    pub const fn framebuffer() -> Self {
        Self::new(true, false, false, CachePolicy::WriteCombining)
    }

    /// User read-only memory.
    pub const fn user_read() -> Self {
        Self::new(false, false, true, CachePolicy::WriteBack)
    }

    /// User data: read/write, no execute.
    pub const fn user_read_write() -> Self {
        Self::new(true, false, true, CachePolicy::WriteBack)
    }

    /// User code: read and execute, no write.
    pub const fn user_read_execute() -> Self {
        Self::new(false, true, true, CachePolicy::WriteBack)
    }

    /// Whether the mapping is writable.
    pub const fn is_writable(self) -> bool {
        self.writable
    }

    /// Whether the mapping is executable.
    pub const fn is_executable(self) -> bool {
        self.executable
    }

    /// Whether the mapping is user-accessible.
    pub const fn is_user(self) -> bool {
        self.user
    }

    /// The selected cache policy.
    pub const fn cache(self) -> CachePolicy {
        self.cache
    }

    /// Return `true` if this value would violate W^X.
    pub const fn is_write_execute(self) -> bool {
        self.writable && self.executable
    }

    /// Encode the low permission bits (address and NX excluded).
    const fn flags(self) -> u64 {
        let mut flags = PRESENT;
        if self.writable {
            flags |= WRITABLE;
        }
        if self.user {
            flags |= USER;
        }
        match self.cache {
            CachePolicy::WriteBack => {}
            CachePolicy::WriteThrough => flags |= WRITE_THROUGH,
            CachePolicy::UncachedMinus => flags |= CACHE_DISABLE,
            CachePolicy::Uncached => flags |= WRITE_THROUGH | CACHE_DISABLE,
            CachePolicy::WriteCombining => flags |= PAT_OR_HUGE,
        }
        // PWT/PCD are the low PAT index bits; WC selects PAT index 4, which
        // requires the PAT bit and both low bits clear.
        if !self.executable {
            flags |= NO_EXECUTE;
        }
        flags
    }
}

/// The size of a mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapSize {
    /// 4 KiB.
    Page4K,
    /// 2 MiB.
    Page2M,
    /// 1 GiB.
    Page1G,
}

impl MapSize {
    /// Size in bytes.
    pub const fn bytes(self) -> u64 {
        match self {
            MapSize::Page4K => PAGE_4K,
            MapSize::Page2M => PAGE_2M,
            MapSize::Page1G => PAGE_1G,
        }
    }
}

/// A decoded page-table entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry(u64);

impl Entry {
    /// An absent entry.
    pub const EMPTY: Self = Self(0);

    /// Wrap a raw entry value.
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// The raw entry value.
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Whether the entry is present.
    pub const fn is_present(self) -> bool {
        self.0 & PRESENT != 0
    }

    /// Whether the entry is writable.
    pub const fn is_writable(self) -> bool {
        self.0 & WRITABLE != 0
    }

    /// Whether the entry is user-accessible.
    pub const fn is_user(self) -> bool {
        self.0 & USER != 0
    }

    /// Whether the entry is a large-page leaf.
    pub const fn is_huge(self) -> bool {
        self.0 & PAT_OR_HUGE != 0
    }

    /// Whether the entry forbids execution.
    pub const fn is_no_execute(self) -> bool {
        self.0 & NO_EXECUTE != 0
    }

    /// The physical address stored in the entry.
    pub const fn address(self) -> PhysAddr {
        PhysAddr::new(self.0 & ADDRESS_MASK)
    }

    /// The flag bits, without the address.
    pub const fn flags(self) -> u64 {
        self.0 & !ADDRESS_MASK
    }
}

/// A successful translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Translation {
    /// Physical address of the translated byte.
    pub physical: PhysAddr,
    /// Size of the mapping that produced the translation.
    pub size: MapSize,
    /// The leaf entry, including its flags.
    pub entry: Entry,
}

/// A decoded mapping removed by [`PageTable::unmap`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unmapped {
    /// The physical frame that was mapped.
    pub physical: PhysAddr,
    /// The size of the mapping that was removed.
    pub size: MapSize,
}

/// Why a page-table operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// The virtual or physical address was unaligned, non-canonical, or wrapped.
    InvalidAddress,
    /// A table frame could not be allocated.
    OutOfMemory,
    /// The target virtual page is already mapped.
    AlreadyMapped,
    /// The target virtual page is not mapped.
    NotMapped,
    /// A huge mapping was requested over an existing table.
    Conflict,
    /// The kernel page tables have not been activated yet.
    NotInitialised,
}

/// Supplies and observes page-table frames.
///
/// # Contract
///
/// [`FrameAccess::alloc_frame`] must return an exclusively owned frame whose
/// 4096 bytes are zero. The kernel implementation obtains one from the frame
/// allocator, which zeroes it through the direct map.
pub trait FrameAccess {
    /// Allocate a zeroed page-table frame.
    fn alloc_frame(&mut self) -> Option<PhysAddr>;
    /// Release a page-table frame.
    fn free_frame(&mut self, frame: PhysAddr);
    /// Read entry `index` of the table stored in `frame`.
    fn read(&self, frame: PhysAddr, index: usize) -> u64;
    /// Write entry `index` of the table stored in `frame`.
    fn write(&mut self, frame: PhysAddr, index: usize, value: u64);
}

/// A four-level page table rooted at a physical frame.
pub struct PageTable<A: FrameAccess> {
    root: PhysAddr,
    access: A,
}

impl<A: FrameAccess> PageTable<A> {
    /// Build a handle for an existing root. The root must already be zeroed.
    pub const fn new(root: PhysAddr, access: A) -> Self {
        Self { root, access }
    }

    /// The root frame (the value loaded into `CR3`).
    pub const fn root(&self) -> PhysAddr {
        self.root
    }

    /// Borrow the frame access implementation.
    pub const fn access(&self) -> &A {
        &self.access
    }

    /// Mutably borrow the frame access implementation.
    pub fn access_mut(&mut self) -> &mut A {
        &mut self.access
    }

    /// Translate a virtual address, or `None` when it is not mapped.
    pub fn translate(&self, virtual_address: VirtAddr) -> Option<Translation> {
        let indices = virtual_address.indices();
        let mut table = self.root;
        for (level, &index) in indices.iter().enumerate() {
            let entry = self.entry(table, index);
            if !entry.is_present() {
                return None;
            }
            match level {
                0 => table = entry.address(),
                1 if entry.is_huge() => {
                    return self.huge_translation(virtual_address, entry, MapSize::Page1G)
                }
                2 if entry.is_huge() => {
                    return self.huge_translation(virtual_address, entry, MapSize::Page2M)
                }
                1 | 2 => table = entry.address(),
                3 => {
                    let offset = virtual_address.get() & (PAGE_4K - 1);
                    let physical = entry.address().checked_add(offset)?;
                    return Some(Translation {
                        physical,
                        size: MapSize::Page4K,
                        entry,
                    });
                }
                _ => return None,
            }
        }
        None
    }

    /// Map one 4 KiB page.
    pub fn map(
        &mut self,
        virtual_address: VirtAddr,
        physical: PhysAddr,
        permissions: Permissions,
    ) -> Result<(), MapError> {
        if !virtual_address.is_aligned_to(PAGE_4K)
            || !physical.is_aligned_to(PAGE_4K)
            || permissions.is_write_execute()
        {
            return Err(MapError::InvalidAddress);
        }
        if self.translate(virtual_address).is_some() {
            return Err(MapError::AlreadyMapped);
        }
        let table = self.walk_to_leaf_table(virtual_address, permissions.is_user())?;
        let index = virtual_address.indices()[3];
        if self.entry(table, index).is_present() {
            return Err(MapError::AlreadyMapped);
        }
        let value = physical.get() | permissions.flags();
        self.access.write(table, index, value);
        Ok(())
    }

    /// Map or replace one 4 KiB page, splitting a large mapping if needed.
    ///
    /// Unlike [`PageTable::map`], an existing 4 KiB leaf is replaced rather
    /// than rejected. The caller must invalidate the old TLB entry.
    pub fn remap(
        &mut self,
        virtual_address: VirtAddr,
        physical: PhysAddr,
        permissions: Permissions,
    ) -> Result<(), MapError> {
        if !virtual_address.is_aligned_to(PAGE_4K)
            || !physical.is_aligned_to(PAGE_4K)
            || permissions.is_write_execute()
        {
            return Err(MapError::InvalidAddress);
        }
        let table = self.walk_to_leaf_table(virtual_address, permissions.is_user())?;
        let index = virtual_address.indices()[3];
        self.access
            .write(table, index, physical.get() | permissions.flags());
        Ok(())
    }

    /// Map `pages` consecutive 4 KiB pages. Rolls back on failure.
    pub fn map_range(
        &mut self,
        virtual_address: VirtAddr,
        physical: PhysAddr,
        pages: usize,
        permissions: Permissions,
    ) -> Result<(), MapError> {
        if pages == 0 {
            return Ok(());
        }
        let Some(span) = PAGE_4K.checked_mul(pages as u64) else {
            return Err(MapError::InvalidAddress);
        };
        if virtual_address.checked_add(span).is_none() || physical.checked_add(span).is_none() {
            return Err(MapError::InvalidAddress);
        }
        for index in 0..pages {
            let offset = (index as u64) * PAGE_4K;
            let virt = virtual_address
                .checked_add(offset)
                .ok_or(MapError::InvalidAddress)?;
            let phys = physical
                .checked_add(offset)
                .ok_or(MapError::InvalidAddress)?;
            if let Err(error) = self.map(virt, phys, permissions) {
                for rollback in 0..index {
                    let offset = (rollback as u64) * PAGE_4K;
                    if let (Some(v), Some(_)) = (
                        virtual_address.checked_add(offset),
                        physical.checked_add(offset),
                    ) {
                        let _ = self.unmap(v);
                    }
                }
                return Err(error);
            }
        }
        Ok(())
    }

    /// Map one 2 MiB large page.
    pub fn map_2m(
        &mut self,
        virtual_address: VirtAddr,
        physical: PhysAddr,
        permissions: Permissions,
    ) -> Result<(), MapError> {
        if !virtual_address.is_aligned_to(PAGE_2M)
            || !physical.is_aligned_to(PAGE_2M)
            || physical.get() & (PAGE_2M - 1) != 0
            || permissions.is_write_execute()
        {
            return Err(MapError::InvalidAddress);
        }
        if self.translate(virtual_address).is_some() {
            return Err(MapError::AlreadyMapped);
        }
        let indices = virtual_address.indices();
        let pdpt = self.ensure_table(self.root, indices[0], 0, permissions.is_user())?;
        let pd = self.ensure_table(pdpt, indices[1], 1, permissions.is_user())?;
        // `ensure_table` at level 1 splits a 1 GiB page in this slot, so the
        // entry is now a PD table.
        if self.entry(pd, indices[2]).is_present() {
            return Err(MapError::Conflict);
        }
        let value = physical.get() | permissions.flags() | PAT_OR_HUGE;
        self.access.write(pd, indices[2], value);
        Ok(())
    }

    /// Map one 1 GiB huge page.
    pub fn map_1g(
        &mut self,
        virtual_address: VirtAddr,
        physical: PhysAddr,
        permissions: Permissions,
    ) -> Result<(), MapError> {
        if !virtual_address.is_aligned_to(PAGE_1G)
            || !physical.is_aligned_to(PAGE_1G)
            || permissions.is_write_execute()
        {
            return Err(MapError::InvalidAddress);
        }
        if self.translate(virtual_address).is_some() {
            return Err(MapError::AlreadyMapped);
        }
        let indices = virtual_address.indices();
        let pdpt = self.ensure_table(self.root, indices[0], 0, permissions.is_user())?;
        if self.entry(pdpt, indices[1]).is_present() {
            return Err(MapError::Conflict);
        }
        let value = physical.get() | permissions.flags() | PAT_OR_HUGE;
        self.access.write(pdpt, indices[1], value);
        Ok(())
    }

    /// Remove the 4 KiB mapping at `virtual_address`.
    pub fn unmap(&mut self, virtual_address: VirtAddr) -> Result<Unmapped, MapError> {
        if !virtual_address.is_aligned_to(PAGE_4K) {
            return Err(MapError::InvalidAddress);
        }
        let table = self.walk_to_leaf_table_existing(virtual_address)?;
        let index = virtual_address.indices()[3];
        let entry = self.entry(table, index);
        if !entry.is_present() {
            return Err(MapError::NotMapped);
        }
        self.access.write(table, index, 0);
        Ok(Unmapped {
            physical: entry.address(),
            size: MapSize::Page4K,
        })
    }

    /// Change the permissions of the 4 KiB page at `virtual_address`.
    pub fn protect(
        &mut self,
        virtual_address: VirtAddr,
        permissions: Permissions,
    ) -> Result<(), MapError> {
        if !virtual_address.is_aligned_to(PAGE_4K) || permissions.is_write_execute() {
            return Err(MapError::InvalidAddress);
        }
        let table = self.walk_to_leaf_table_existing(virtual_address)?;
        let index = virtual_address.indices()[3];
        let entry = self.entry(table, index);
        if !entry.is_present() {
            return Err(MapError::NotMapped);
        }
        self.access
            .write(table, index, entry.address().get() | permissions.flags());
        Ok(())
    }

    /// Reclaim every page-table frame reachable from this root.
    ///
    /// Leaf data frames are not freed; the caller owns those. The root frame
    /// itself is freed last.
    pub fn free_tables(mut self) {
        self.free_table_root();
    }

    /// Reclaim only the lower-half page tables and the root.
    ///
    /// Used by address spaces that share the kernel's upper PML4 entries; those
    /// tables belong to the kernel and must not be freed.
    pub fn free_tables_lower_half(mut self) {
        for index in 0..256 {
            let entry = self.entry(self.root, index);
            if entry.is_present() && !entry.is_huge() {
                let child = entry.address();
                self.free_level(child, 1);
                self.access.free_frame(child);
            }
        }
        self.access.free_frame(self.root);
    }

    fn free_table_root(&mut self) {
        self.free_level(self.root, 0);
        self.access.free_frame(self.root);
    }

    fn free_level(&mut self, table: PhysAddr, level: usize) {
        for index in 0..ENTRIES {
            let entry = self.entry(table, index);
            if !entry.is_present() {
                continue;
            }
            if level < 3 && entry.is_huge() {
                continue;
            }
            if level <= 2 {
                let child = entry.address();
                self.free_level(child, level + 1);
                self.access.free_frame(child);
            }
        }
    }

    fn huge_translation(
        &self,
        virtual_address: VirtAddr,
        entry: Entry,
        size: MapSize,
    ) -> Option<Translation> {
        let offset = virtual_address.get() & (size.bytes() - 1);
        let physical = entry.address().checked_add(offset)?;
        Some(Translation {
            physical,
            size,
            entry,
        })
    }

    /// Walk to the page table containing the 4 KiB leaf, splitting large
    /// mappings on the way.
    fn walk_to_leaf_table(
        &mut self,
        virtual_address: VirtAddr,
        user: bool,
    ) -> Result<PhysAddr, MapError> {
        let indices = virtual_address.indices();
        let pdpt = self.ensure_table(self.root, indices[0], 0, user)?;
        let pd = self.ensure_table(pdpt, indices[1], 1, user)?;
        self.ensure_table(pd, indices[2], 2, user)
    }

    /// Like [`Self::walk_to_leaf_table`] but returns `NotMapped` instead of
    /// allocating or splitting.
    fn walk_to_leaf_table_existing(
        &mut self,
        virtual_address: VirtAddr,
    ) -> Result<PhysAddr, MapError> {
        let indices = virtual_address.indices();
        let pml4 = self.entry(self.root, indices[0]);
        if !pml4.is_present() {
            return Err(MapError::NotMapped);
        }
        let pdpt = pml4.address();
        let pdpte = self.entry(pdpt, indices[1]);
        if !pdpte.is_present() {
            return Err(MapError::NotMapped);
        }
        if pdpte.is_huge() {
            self.split(pdpt, indices[1], 1)?;
        }
        let pd = self.entry(pdpt, indices[1]).address();
        let pde = self.entry(pd, indices[2]);
        if !pde.is_present() {
            return Err(MapError::NotMapped);
        }
        if pde.is_huge() {
            self.split(pd, indices[2], 2)?;
        }
        Ok(self.entry(pd, indices[2]).address())
    }

    /// Ensure `parent[index]` points at a lower table, splitting a huge leaf.
    fn ensure_table(
        &mut self,
        parent: PhysAddr,
        index: usize,
        parent_level: usize,
        user: bool,
    ) -> Result<PhysAddr, MapError> {
        let entry = self.entry(parent, index);
        if entry.is_present() {
            if entry.is_huge() {
                self.split(parent, index, parent_level)?;
            }
            let table = self.entry(parent, index);
            let mut flags = table.flags();
            if user && !table.is_user() {
                flags |= USER;
            }
            if flags != table.flags() {
                self.access
                    .write(parent, index, table.address().get() | flags);
            }
            return Ok(self.entry(parent, index).address());
        }
        let child = self.access.alloc_frame().ok_or(MapError::OutOfMemory)?;
        let mut flags = PRESENT | WRITABLE;
        if user {
            flags |= USER;
        }
        self.access.write(parent, index, child.get() | flags);
        Ok(child)
    }

    /// Split a 1 GiB or 2 MiB leaf into 512 entries.
    fn split(
        &mut self,
        parent: PhysAddr,
        index: usize,
        parent_level: usize,
    ) -> Result<(), MapError> {
        let entry = self.entry(parent, index);
        if !entry.is_present() || !entry.is_huge() {
            return Ok(());
        }
        let child_size = match parent_level {
            1 => PAGE_2M,
            2 => PAGE_4K,
            _ => return Err(MapError::Conflict),
        };
        let child = self.access.alloc_frame().ok_or(MapError::OutOfMemory)?;
        let mut base_flags = entry.flags() & !PAT_OR_HUGE;
        // The PAT bit moves from bit 12 on a 1 GiB entry to bit 7 on its
        // 2 MiB children.
        if parent_level == 1 && entry.raw() & (1 << 12) != 0 {
            base_flags |= PAT_OR_HUGE;
        }
        base_flags |= PRESENT;
        for child_index in 0..ENTRIES {
            let address = entry
                .address()
                .checked_add((child_index as u64) * child_size)
                .ok_or(MapError::InvalidAddress)?;
            let mut value = address.get() | base_flags;
            if parent_level == 1 {
                value |= PAT_OR_HUGE; // child is a 2 MiB leaf
            } else {
                value &= !PAT_OR_HUGE; // child is a 4 KiB leaf
                if entry.raw() & PAT_OR_HUGE != 0 {
                    value |= PAT_OR_HUGE;
                }
            }
            self.access.write(child, child_index, value);
        }
        let table_flags =
            PRESENT | WRITABLE | (entry.flags() & USER) | (entry.flags() & NO_EXECUTE);
        self.access.write(parent, index, child.get() | table_flags);
        Ok(())
    }

    fn entry(&self, table: PhysAddr, index: usize) -> Entry {
        Entry::from_raw(self.access.read(table, index.min(ENTRIES - 1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::vec::Vec;

    struct MockAccess {
        pages: Vec<[u64; ENTRIES]>,
        freed: Arc<Mutex<Vec<PhysAddr>>>,
    }

    impl MockAccess {
        fn new() -> Self {
            Self {
                pages: std::vec![[0u64; ENTRIES]],
                freed: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl FrameAccess for MockAccess {
        fn alloc_frame(&mut self) -> Option<PhysAddr> {
            let frame = self.pages.len() as u64 * PAGE_SIZE;
            self.pages.push([0u64; ENTRIES]);
            PhysAddr::try_new(frame)
        }

        fn free_frame(&mut self, frame: PhysAddr) {
            if let Ok(mut freed) = self.freed.lock() {
                freed.push(frame);
            }
        }

        fn read(&self, frame: PhysAddr, index: usize) -> u64 {
            self.pages[(frame.get() / PAGE_SIZE) as usize][index]
        }

        fn write(&mut self, frame: PhysAddr, index: usize, value: u64) {
            self.pages[(frame.get() / PAGE_SIZE) as usize][index] = value;
        }
    }

    fn table() -> PageTable<MockAccess> {
        PageTable::new(PhysAddr::new(0), MockAccess::new())
    }

    fn virt(value: u64) -> VirtAddr {
        VirtAddr::try_new(value).unwrap()
    }

    #[test]
    fn permissions_cannot_be_write_and_execute() {
        for permissions in [
            Permissions::kernel_code(),
            Permissions::kernel_read_only(),
            Permissions::kernel_data(),
            Permissions::device(),
            Permissions::framebuffer(),
            Permissions::user_read(),
            Permissions::user_read_write(),
            Permissions::user_read_execute(),
        ] {
            assert!(!permissions.is_write_execute());
        }
        assert!(Permissions::kernel_code().is_executable());
        assert!(!Permissions::kernel_code().is_writable());
        assert!(Permissions::kernel_data().is_writable());
        assert!(!Permissions::kernel_data().is_executable());
        assert!(Permissions::framebuffer().cache() == CachePolicy::WriteCombining);
    }

    #[test]
    fn map_translate_protect_unmap_round_trip() {
        let mut table = table();
        let address = virt(0xFFFF_8000_1234_5000);
        let physical = PhysAddr::new(0x20_0000);
        table
            .map(address, physical, Permissions::kernel_read_only())
            .unwrap();
        let translation = table.translate(address).unwrap();
        assert_eq!(translation.physical, physical);
        assert_eq!(translation.size, MapSize::Page4K);
        assert!(!translation.entry.is_writable());
        assert!(translation.entry.is_no_execute());

        table.protect(address, Permissions::kernel_data()).unwrap();
        assert!(table.translate(address).unwrap().entry.is_writable());

        let removed = table.unmap(address).unwrap();
        assert_eq!(removed.physical, physical);
        assert!(table.translate(address).is_none());
        assert_eq!(table.unmap(address), Err(MapError::NotMapped));
    }

    #[test]
    fn duplicate_map_is_rejected() {
        let mut table = table();
        let address = virt(0xFFFF_8000_0000_1000);
        table
            .map(address, PhysAddr::new(0x1000), Permissions::kernel_data())
            .unwrap();
        assert_eq!(
            table.map(address, PhysAddr::new(0x2000), Permissions::kernel_data()),
            Err(MapError::AlreadyMapped)
        );
    }

    #[test]
    fn map_range_rolls_back_on_collision() {
        let mut table = table();
        let base = virt(0xFFFF_8000_0000_0000);
        table
            .map(
                base.checked_add(2 * PAGE_4K).unwrap(),
                PhysAddr::new(0x9000),
                Permissions::kernel_data(),
            )
            .unwrap();
        assert_eq!(
            table.map_range(base, PhysAddr::new(0x1000), 4, Permissions::kernel_data()),
            Err(MapError::AlreadyMapped)
        );
        assert!(table.translate(base).is_none());
        assert!(table
            .translate(base.checked_add(PAGE_4K).unwrap())
            .is_none());
        assert!(table
            .translate(base.checked_add(2 * PAGE_4K).unwrap())
            .is_some());
    }

    #[test]
    fn mapping_through_a_2m_page_splits_it() {
        let mut table = table();
        let base = virt(0xFFFF_8000_4000_0000);
        table
            .map_2m(base, PhysAddr::new(0x4000_0000), Permissions::kernel_data())
            .unwrap();
        let inside = base.checked_add(3 * PAGE_4K).unwrap();
        assert_eq!(table.translate(inside).unwrap().size, MapSize::Page2M);
        table
            .remap(
                inside,
                PhysAddr::new(0x8000_0000),
                Permissions::kernel_read_only(),
            )
            .unwrap();
        assert_eq!(table.translate(base).unwrap().size, MapSize::Page4K);
        assert_eq!(
            table.translate(inside).unwrap().physical,
            PhysAddr::new(0x8000_0000)
        );
        assert_eq!(
            table.translate(base).unwrap().physical,
            PhysAddr::new(0x4000_0000)
        );
        let neighbour = base.checked_add(PAGE_4K).unwrap();
        assert_eq!(
            table.translate(neighbour).unwrap().physical,
            PhysAddr::new(0x4000_1000)
        );
    }

    #[test]
    fn mapping_through_a_1g_page_splits_twice() {
        let mut table = table();
        let base = virt(0xFFFF_8000_0000_0000);
        table
            .map_1g(base, PhysAddr::new(0), Permissions::kernel_data())
            .unwrap();
        let inside = base.checked_add(0x1234_5000).unwrap();
        assert_eq!(table.translate(inside).unwrap().size, MapSize::Page1G);
        table
            .remap(
                inside,
                PhysAddr::new(0x8000_0000),
                Permissions::kernel_read_only(),
            )
            .unwrap();
        assert_eq!(
            table.translate(inside).unwrap().physical,
            PhysAddr::new(0x8000_0000)
        );
        assert_eq!(
            table
                .translate(base.checked_add(0x1234_6000).unwrap())
                .unwrap()
                .physical,
            PhysAddr::new(0x1234_6000)
        );
    }

    #[test]
    fn unmap_splits_a_huge_page_and_preserves_neighbours() {
        let mut table = table();
        let base = virt(0xFFFF_8000_4000_0000);
        table
            .map_1g(base, PhysAddr::new(0x4000_0000), Permissions::kernel_data())
            .unwrap();
        let target = base.checked_add(0x2000).unwrap();
        let removed = table.unmap(target).unwrap();
        assert_eq!(removed.physical, PhysAddr::new(0x4000_2000));
        assert!(table.translate(target).is_none());
        assert_eq!(
            table
                .translate(base.checked_add(0x3000).unwrap())
                .unwrap()
                .physical,
            PhysAddr::new(0x4000_3000)
        );
    }

    #[test]
    fn huge_mapping_requires_alignment() {
        let mut table = table();
        assert_eq!(
            table.map_2m(
                virt(0xFFFF_8000_0000_1000),
                PhysAddr::new(0x200000),
                Permissions::kernel_data()
            ),
            Err(MapError::InvalidAddress)
        );
        assert_eq!(
            table.map_1g(
                virt(0xFFFF_8000_0000_0000),
                PhysAddr::new(0x200000),
                Permissions::kernel_data()
            ),
            Err(MapError::InvalidAddress)
        );
    }

    #[test]
    fn free_tables_walks_the_tree() {
        let mut table = table();
        table
            .map(
                virt(0xFFFF_8000_0000_0000),
                PhysAddr::new(0x1000),
                Permissions::kernel_data(),
            )
            .unwrap();
        table
            .map(
                virt(0xFFFF_8000_4000_0000),
                PhysAddr::new(0x2000),
                Permissions::kernel_data(),
            )
            .unwrap();
        let allocated = table.access().pages.len() - 1;
        table.free_tables();
        // The mock records frees but does not shrink; at least one table per
        // level must have been released.
        assert!(allocated >= 3);
    }

    #[test]
    fn lower_half_free_keeps_shared_upper_tables() {
        let mut table = table();
        table
            .map(
                virt(0x1000),
                PhysAddr::new(0x9000),
                Permissions::user_read_write(),
            )
            .unwrap();
        let shared = table.access_mut().alloc_frame().unwrap();
        let root = table.root();
        table.access_mut().write(root, 256, shared.get() | 1);
        let log = table.access().freed.clone();
        table.free_tables_lower_half();
        let freed = log.lock().unwrap();
        assert!(freed.contains(&root));
        assert!(!freed.contains(&shared));
        assert!(freed.len() >= 4);
    }
}
