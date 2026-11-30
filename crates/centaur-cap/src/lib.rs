//! Capabilities: handles, rights, and a per-process handle table.
//!
//! A capability is an unforgeable reference to a kernel object, attenuated by a
//! [`Rights`] mask. Handles are `(index, generation)` pairs so a stale handle
//! (one whose slot was dropped and reused) can never alias a later object: the
//! slot's generation is bumped on every drop, so the old generation no longer
//! matches.
//!
//! The core invariant is **rights can only decrease**. [`HandleTable::dup`] and
//! [`HandleTable::restrict`] both apply a mask (`old & mask`), which can only
//! clear bits, never set them. There is no operation that grants a right a
//! handle does not already have.
//!
//! The table is generic over the stored object so it can be tested on the host
//! with a mock; the kernel instantiates it with its `Arc<KernelObject>` values.

#![no_std]
#![deny(missing_docs)]

extern crate alloc;

use alloc::vec::Vec;
use bitflags::bitflags;
use centaur_sec::ct_eq_u32;

bitflags! {
    /// Rights granted by a capability handle.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Rights: u32 {
        /// Read access.
        const READ = 1 << 0;
        /// Write access.
        const WRITE = 1 << 1;
        /// Map the object into an address space.
        const MAP = 1 << 2;
        /// Duplicate the handle.
        const DUP = 1 << 3;
        /// Transfer the handle to another process.
        const TRANSFER = 1 << 4;
        /// Wait on the object.
        const WAIT = 1 << 5;
        /// Signal the object.
        const SIGNAL = 1 << 6;
        /// Terminate the object's process or thread.
        const KILL = 1 << 7;
        /// Connect a socket.
        const CONNECT = 1 << 8;
        /// Accept a connection.
        const ACCEPT = 1 << 9;
        /// Send on a socket.
        const SEND = 1 << 10;
        /// Receive from a socket.
        const RECV = 1 << 11;
        /// Bind a socket to a port.
        const BIND = 1 << 12;
        /// Listen on a socket.
        const LISTEN = 1 << 13;
        /// Control and read Hoofprint trace buffers.
        const TRACE = 1 << 14;
    }
}

/// A capability handle: a slot index plus a generation guarding against reuse.
///
/// The raw 64-bit wire form packs the index in the low 32 bits and the
/// generation in the high 32 bits, so it crosses the system-call boundary as a
/// single register value.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Handle {
    index: u32,
    generation: u32,
}

impl Handle {
    /// Build a handle from an index and generation.
    pub const fn new(index: u32, generation: u32) -> Self {
        Self { index, generation }
    }

    /// The slot index.
    pub const fn index(self) -> u32 {
        self.index
    }

    /// The generation.
    pub const fn generation(self) -> u32 {
        self.generation
    }

    /// Pack into the raw 64-bit wire form.
    pub const fn to_raw(self) -> u64 {
        (self.generation as u64) << 32 | self.index as u64
    }

    /// Unpack the raw 64-bit wire form.
    pub const fn from_raw(raw: u64) -> Self {
        Self {
            index: raw as u32,
            generation: (raw >> 32) as u32,
        }
    }
}

/// Why a handle operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapError {
    /// The handle is stale or out of range.
    BadHandle,
    /// The handle does not grant a required right.
    MissingRight,
}

/// One slot in a [`HandleTable`].
struct Slot<T> {
    object: Option<T>,
    rights: Rights,
    generation: u32,
}

/// A per-process handle table.
///
/// `T` is the stored object; [`HandleTable::dup`] clones it, so the kernel uses
/// `Arc<KernelObject>` (a cheap reference-counted clone) as `T`.
pub struct HandleTable<T> {
    slots: Vec<Slot<T>>,
}

impl<T> Default for HandleTable<T> {
    fn default() -> Self {
        Self { slots: Vec::new() }
    }
}

impl<T: Clone> HandleTable<T> {
    /// Create an empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert `object` with `rights` and return its handle.
    pub fn insert(&mut self, object: T, rights: Rights) -> Handle {
        let index = match self.slots.iter().position(|slot| slot.object.is_none()) {
            Some(index) => index,
            None => {
                self.slots.push(Slot {
                    object: None,
                    rights: Rights::empty(),
                    generation: 0,
                });
                self.slots.len() - 1
            }
        };
        let slot = &mut self.slots[index];
        let handle = Handle::new(index as u32, slot.generation);
        slot.object = Some(object);
        slot.rights = rights;
        handle
    }

    /// Resolve a handle to a shared reference, or `None` when it is stale.
    pub fn get(&self, handle: Handle) -> Option<&T> {
        let slot = self.slots.get(handle.index() as usize)?;
        if !ct_eq_u32(slot.generation, handle.generation()) {
            return None;
        }
        slot.object.as_ref()
    }

    /// Resolve a handle to a mutable reference, or `None` when it is stale.
    pub fn get_mut(&mut self, handle: Handle) -> Option<&mut T> {
        let slot = self.slots.get_mut(handle.index() as usize)?;
        if !ct_eq_u32(slot.generation, handle.generation()) {
            return None;
        }
        slot.object.as_mut()
    }

    /// Return the rights of a handle, or `None` when it is stale.
    pub fn rights(&self, handle: Handle) -> Option<Rights> {
        let slot = self.slots.get(handle.index() as usize)?;
        if !ct_eq_u32(slot.generation, handle.generation()) {
            return None;
        }
        Some(slot.rights)
    }

    /// Duplicate `handle` with rights attenuated to `rights_mask`.
    ///
    /// Requires the `DUP` right. The new handle's rights are
    /// `old_rights & rights_mask`, so they can never exceed the original.
    pub fn dup(&mut self, handle: Handle, rights_mask: Rights) -> Result<Handle, CapError> {
        let (object, rights) = {
            let slot = self
                .slots
                .get(handle.index() as usize)
                .ok_or(CapError::BadHandle)?;
            if !ct_eq_u32(slot.generation, handle.generation()) {
                return Err(CapError::BadHandle);
            }
            if !slot.rights.contains(Rights::DUP) {
                return Err(CapError::MissingRight);
            }
            (slot.object.clone().ok_or(CapError::BadHandle)?, slot.rights)
        };
        Ok(self.insert(object, rights & rights_mask))
    }

    /// Restrict `handle` to `rights_mask` (intersection, so rights only decrease).
    pub fn restrict(&mut self, handle: Handle, rights_mask: Rights) -> Result<(), CapError> {
        let slot = self
            .slots
            .get_mut(handle.index() as usize)
            .ok_or(CapError::BadHandle)?;
        if !ct_eq_u32(slot.generation, handle.generation()) {
            return Err(CapError::BadHandle);
        }
        slot.rights &= rights_mask;
        Ok(())
    }

    /// Drop `handle`, freeing its slot and bumping its generation.
    ///
    /// Returns `true` when the handle was live and was dropped.
    pub fn drop(&mut self, handle: Handle) -> bool {
        let Some(slot) = self.slots.get_mut(handle.index() as usize) else {
            return false;
        };
        if !ct_eq_u32(slot.generation, handle.generation()) {
            return false;
        }
        slot.object = None;
        slot.rights = Rights::empty();
        slot.generation = slot.generation.wrapping_add(1);
        true
    }

    /// Iterate over the live objects in slot order.
    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.slots.iter().filter_map(|slot| slot.object.as_ref())
    }

    /// Number of live handles.
    pub fn len(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.object.is_some())
            .count()
    }

    /// Whether the table holds no live handles.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mock object with an identity, so a stale handle can be shown to never
    /// resolve to a later object in the same slot.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Mock(u32);

    #[test]
    fn insert_and_resolve() {
        let mut table = HandleTable::new();
        let handle = table.insert(Mock(7), Rights::READ | Rights::DUP);
        assert_eq!(table.get(handle), Some(&Mock(7)));
        assert_eq!(table.rights(handle), Some(Rights::READ | Rights::DUP));
    }

    #[test]
    fn stale_generation_never_resolves() {
        let mut table = HandleTable::new();
        let first = table.insert(Mock(1), Rights::all());
        assert!(table.drop(first));
        // The slot is reused with a bumped generation.
        let second = table.insert(Mock(2), Rights::all());
        assert_eq!(first.index(), second.index());
        assert_ne!(first.generation(), second.generation());
        // The old handle must not resolve to the new object.
        assert_eq!(table.get(first), None);
        assert_eq!(table.get(second), Some(&Mock(2)));
    }

    #[test]
    fn dropping_twice_fails() {
        let mut table = HandleTable::new();
        let handle = table.insert(Mock(1), Rights::all());
        assert!(table.drop(handle));
        assert!(!table.drop(handle));
    }

    #[test]
    fn dup_requires_the_dup_right() {
        let mut table = HandleTable::new();
        let no_dup = table.insert(Mock(1), Rights::READ);
        assert_eq!(table.dup(no_dup, Rights::READ), Err(CapError::MissingRight));
    }

    #[test]
    fn dup_attenuates_rights() {
        let mut table = HandleTable::new();
        let original = table.insert(Mock(1), Rights::READ | Rights::WRITE | Rights::DUP);
        let duplicate = table.dup(original, Rights::READ).expect("dup works");
        assert_eq!(table.rights(duplicate), Some(Rights::READ));
        assert_eq!(
            table.rights(original),
            Some(Rights::READ | Rights::WRITE | Rights::DUP)
        );
    }

    #[test]
    fn restrict_only_removes_rights() {
        let mut table = HandleTable::new();
        let handle = table.insert(Mock(1), Rights::READ | Rights::WRITE);
        table
            .restrict(handle, Rights::READ)
            .expect("restrict works");
        assert_eq!(table.rights(handle), Some(Rights::READ));
        // Restricting away a right the handle no longer has is a no-op.
        table
            .restrict(handle, Rights::WRITE)
            .expect("restrict works");
        assert_eq!(table.rights(handle), Some(Rights::empty()));
    }

    #[test]
    fn stale_handle_operations_fail() {
        let mut table = HandleTable::new();
        let handle = table.insert(Mock(1), Rights::all());
        table.drop(handle);
        assert_eq!(table.get(handle), None);
        assert_eq!(table.rights(handle), None);
        assert_eq!(table.dup(handle, Rights::READ), Err(CapError::BadHandle));
        assert_eq!(
            table.restrict(handle, Rights::READ),
            Err(CapError::BadHandle)
        );
        assert!(!table.drop(handle));
    }

    #[test]
    fn forged_generations_are_rejected() {
        let mut table = HandleTable::new();
        let handle = table.insert(Mock(7), Rights::READ | Rights::DUP);
        // An attacker who can guess the index still cannot guess the
        // generation; bumping it must not resolve.
        let forged = Handle::new(handle.index(), handle.generation().wrapping_add(1));
        assert_eq!(table.get(forged), None);
        assert_eq!(table.rights(forged), None);
        assert_eq!(table.dup(forged, Rights::READ), Err(CapError::BadHandle));
        assert!(!table.drop(forged));
    }

    #[test]
    fn slot_reuse_does_not_alias_a_stale_handle() {
        let mut table = HandleTable::new();
        let old = table.insert(Mock(1), Rights::all());
        assert!(table.drop(old));
        // The next insert reuses the slot with a new generation.
        let new = table.insert(Mock(2), Rights::READ);
        assert_eq!(old.index(), new.index());
        assert_ne!(old.generation(), new.generation());
        assert_eq!(table.get(old), None);
        assert_eq!(table.get(new).map(|mock| mock.0), Some(2));
    }

    #[test]
    fn confused_deputy_cannot_exceed_transferred_rights() {
        // The parent holds READ|WRITE. Transferring to a child with only READ
        // (as proc_spawn does) must not leave WRITE reachable through the
        // child's table.
        let mut parent = HandleTable::new();
        let parent_handle = parent.insert(Mock(1), Rights::READ | Rights::WRITE);
        let parent_rights = parent.rights(parent_handle).expect("parent rights");

        let mut child = HandleTable::new();
        let child_handle = child.insert(Mock(1), parent_rights & Rights::READ);
        let child_rights = child.rights(child_handle).expect("child rights");
        assert!(child_rights.contains(Rights::READ));
        assert!(!child_rights.contains(Rights::WRITE));
        // No duplicate/transfer right either, so the child cannot amplify it.
        assert_eq!(
            child.dup(child_handle, Rights::all()),
            Err(CapError::MissingRight)
        );
    }

    proptest::proptest! {
        #[test]
        fn random_sequences_never_increase_rights_or_alias(
            ops in proptest::collection::vec(0u8..=3u8, 1..64),
        ) {
            let mut table = HandleTable::new();
            // Live handles: raw -> (handle, rights it was created with).
            let mut live: Vec<(Handle, Rights)> = Vec::new();
            // Raw handles that have been dropped.
            let mut dropped: Vec<Handle> = Vec::new();

            for op in ops {
                match op % 4 {
                    0 => {
                        // Insert with a random-ish rights mask derived from the op count.
                        let rights = Rights::from_bits_retain(op as u32 * 0x9E37);
                        let handle = table.insert(Mock(op as u32), rights);
                        live.push((handle, rights));
                    }
                    1 => {
                        // Dup a random live handle.
                        if let Some(&(handle, _)) = live.last() {
                            let mask = Rights::from_bits_retain(op as u32 * 0x7);
                            if let Ok(new_handle) = table.dup(handle, mask) {
                                let new_rights = table.rights(new_handle).unwrap();
                                live.push((new_handle, new_rights));
                            }
                        }
                    }
                    2 => {
                        // Restrict a random live handle.
                        if let Some(&(handle, _)) = live.last() {
                            let mask = Rights::from_bits_retain(op as u32 * 0x3);
                            let _ = table.restrict(handle, mask);
                            if let Some(rights) = table.rights(handle) {
                                if let Some(entry) = live.iter_mut().find(|(h, _)| *h == handle) {
                                    entry.1 = rights;
                                }
                            }
                        }
                    }
                    _ => {
                        // Drop a random live handle.
                        if let Some(&(handle, _)) = live.last() {
                            if table.drop(handle) {
                                if let Some(index) = live.iter().position(|(h, _)| *h == handle) {
                                    live.remove(index);
                                }
                                dropped.push(handle);
                            }
                        }
                    }
                }

                // Invariant: no live handle's rights exceed what it was created
                // with.
                for &(handle, created) in &live {
                    let current = table.rights(handle).expect("live handle resolves");
                    assert!(current.bits() & !created.bits() == 0, "rights increased");
                }
                // Invariant: a dropped handle never resolves.
                for &handle in &dropped {
                    assert_eq!(table.get(handle), None, "stale handle aliased");
                }
            }
        }
    }
}
