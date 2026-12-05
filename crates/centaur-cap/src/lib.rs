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

#[cfg(test)]
#[path = "../../test-config.rs"]
mod test_config;

extern crate alloc;

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bitflags::bitflags;
use centaur_lock::SpinLock;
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

/// Next delegation-node id. Ids make revocation and test diagnostics readable;
/// handle generations remain the primary stale-handle guard.
static NEXT_NODE_ID: AtomicU64 = AtomicU64::new(1);

/// One node in a capability delegation tree.
struct CapNode {
    id: u64,
    revoked: AtomicBool,
    parent: SpinLock<Option<Arc<CapNode>>>,
    children: SpinLock<Vec<Weak<CapNode>>>,
}

impl CapNode {
    fn new(parent: Option<Arc<CapNode>>) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_NODE_ID.fetch_add(1, Ordering::Relaxed),
            revoked: AtomicBool::new(false),
            parent: SpinLock::new(parent),
            children: SpinLock::new(Vec::new()),
        })
    }

    /// Mark this node and every delegated descendant revoked.
    ///
    /// The walk is iterative and holds only one child-list lock at a time. It is
    /// bounded by the number of live tokens, which the per-process handle limit
    /// and the channel message limit bound.
    fn mark_revoked(self: &Arc<Self>) {
        let mut stack = alloc::vec![Arc::clone(self)];
        while let Some(node) = stack.pop() {
            if node.revoked.swap(true, Ordering::AcqRel) {
                continue;
            }
            let children = node.children.lock();
            for child in children.iter() {
                if let Some(child) = child.upgrade() {
                    stack.push(child);
                }
            }
        }
    }

    fn unlink_from_parent(&self) {
        let parent = self.parent.lock().clone();
        if let Some(parent) = parent {
            let pointer = self as *const CapNode;
            parent.children.lock().retain(|child| {
                child
                    .upgrade()
                    .is_some_and(|child| Arc::as_ptr(&child) != pointer)
            });
        }
    }
}

/// A delegation token shared by every handle derived from one capability.
///
/// Revoking a token invalidates the whole subtree rooted at it, including
/// copies that were transferred over a channel or inherited by a child
/// process. Tokens are cheap `Arc` clones; the data they protect stays where it
/// always was, in the process handle table.
#[derive(Clone)]
pub struct CapToken(Arc<CapNode>);

impl CapToken {
    /// Create a fresh root token.
    pub fn root() -> Self {
        Self(CapNode::new(None))
    }

    /// Create a child of this token.
    ///
    /// Revoking `self` revokes the child; revoking the child never affects
    /// `self` or its other children.
    pub fn child(&self) -> Self {
        let child = CapNode::new(Some(Arc::clone(&self.0)));
        self.0.children.lock().push(Arc::downgrade(&child));
        Self(child)
    }

    /// Whether this token or any ancestor has been revoked.
    pub fn is_revoked(&self) -> bool {
        let mut node = Some(Arc::clone(&self.0));
        while let Some(current) = node {
            if current.revoked.load(Ordering::Acquire) {
                return true;
            }
            let parent = current.parent.lock().clone();
            node = parent;
        }
        false
    }

    /// Revoke this token and every token delegated from it.
    pub fn revoke(&self) {
        self.0.mark_revoked();
    }

    /// The node id (for tests and diagnostics).
    pub fn id(&self) -> u64 {
        self.0.id
    }

    /// Number of live child tokens (for tests and diagnostics).
    pub fn child_count(&self) -> usize {
        self.0
            .children
            .lock()
            .iter()
            .filter(|child| child.upgrade().is_some())
            .count()
    }

    /// The parent node id, if this token was delegated from another handle.
    pub fn parent_id(&self) -> Option<u64> {
        self.0.parent.lock().as_ref().map(|parent| parent.id)
    }
}

impl Drop for CapNode {
    fn drop(&mut self) {
        self.unlink_from_parent();
    }
}

/// One slot in a [`HandleTable`].
struct Slot<T> {
    object: Option<T>,
    rights: Rights,
    generation: u32,
    token: Option<CapToken>,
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
    ///
    /// The new handle is a fresh root of a delegation tree.
    pub fn insert(&mut self, object: T, rights: Rights) -> Handle {
        self.insert_with_token(object, rights, CapToken::root())
    }

    /// Insert a capability delegated from `parent`.
    ///
    /// Revoking `parent` (or any ancestor) makes the new handle unusable. Used
    /// for handles received over a channel and for capabilities inherited by a
    /// child process.
    pub fn insert_child(&mut self, object: T, rights: Rights, parent: &CapToken) -> Handle {
        self.insert_with_token(object, rights, parent.child())
    }

    /// Insert a capability carrying an explicit delegation token.
    pub fn insert_with_token(&mut self, object: T, rights: Rights, token: CapToken) -> Handle {
        let index = match self.slots.iter().position(|slot| slot.object.is_none()) {
            Some(index) => index,
            None => {
                self.slots.push(Slot {
                    object: None,
                    rights: Rights::empty(),
                    generation: 0,
                    token: None,
                });
                self.slots.len() - 1
            }
        };
        let slot = &mut self.slots[index];
        let handle = Handle::new(index as u32, slot.generation);
        slot.object = Some(object);
        slot.rights = rights;
        slot.token = Some(token);
        handle
    }

    /// Resolve a handle to a shared reference, or `None` when it is stale or
    /// anything in its delegation chain has been revoked.
    pub fn get(&self, handle: Handle) -> Option<&T> {
        let slot = self.slots.get(handle.index() as usize)?;
        if !ct_eq_u32(slot.generation, handle.generation()) || slot_revoked(slot) {
            return None;
        }
        slot.object.as_ref()
    }

    /// Resolve a handle to a mutable reference, or `None` when it is stale or
    /// revoked.
    pub fn get_mut(&mut self, handle: Handle) -> Option<&mut T> {
        let slot = self.slots.get_mut(handle.index() as usize)?;
        if !ct_eq_u32(slot.generation, handle.generation()) || slot_revoked(slot) {
            return None;
        }
        slot.object.as_mut()
    }

    /// Return the rights of a handle, or `None` when it is stale or revoked.
    pub fn rights(&self, handle: Handle) -> Option<Rights> {
        let slot = self.slots.get(handle.index() as usize)?;
        if !ct_eq_u32(slot.generation, handle.generation()) || slot_revoked(slot) {
            return None;
        }
        Some(slot.rights)
    }

    /// Return a handle's delegation token, or `None` when it is stale or
    /// revoked. The caller can create a child token to delegate the capability
    /// while keeping its own handle.
    pub fn token(&self, handle: Handle) -> Option<CapToken> {
        let slot = self.slots.get(handle.index() as usize)?;
        if !ct_eq_u32(slot.generation, handle.generation()) || slot_revoked(slot) {
            return None;
        }
        slot.token.clone()
    }

    /// Duplicate `handle` with rights attenuated to `rights_mask`.
    ///
    /// Requires the `DUP` right. The new handle's rights are
    /// `old_rights & rights_mask`, so they can never exceed the original. The
    /// duplicate is a child in the delegation tree: revoking the original also
    /// revokes the duplicate, never the other way round.
    pub fn dup(&mut self, handle: Handle, rights_mask: Rights) -> Result<Handle, CapError> {
        let (object, rights, token) = {
            let slot = self
                .slots
                .get(handle.index() as usize)
                .ok_or(CapError::BadHandle)?;
            if !ct_eq_u32(slot.generation, handle.generation()) || slot_revoked(slot) {
                return Err(CapError::BadHandle);
            }
            if !slot.rights.contains(Rights::DUP) {
                return Err(CapError::MissingRight);
            }
            (
                slot.object.clone().ok_or(CapError::BadHandle)?,
                slot.rights,
                slot.token.clone().ok_or(CapError::BadHandle)?,
            )
        };
        Ok(self.insert_child(object, rights & rights_mask, &token))
    }

    /// Restrict `handle` to `rights_mask` (intersection, so rights only decrease).
    pub fn restrict(&mut self, handle: Handle, rights_mask: Rights) -> Result<(), CapError> {
        let slot = self
            .slots
            .get_mut(handle.index() as usize)
            .ok_or(CapError::BadHandle)?;
        if !ct_eq_u32(slot.generation, handle.generation()) || slot_revoked(slot) {
            return Err(CapError::BadHandle);
        }
        slot.rights &= rights_mask;
        Ok(())
    }

    /// Revoke `handle` and every capability delegated from it.
    ///
    /// The slot is cleared and its generation bumped, so the raw handle never
    /// resolves again. Unrelated capabilities, including ancestors and
    /// siblings, are unaffected.
    pub fn revoke(&mut self, handle: Handle) -> Result<(), CapError> {
        let slot = self
            .slots
            .get_mut(handle.index() as usize)
            .ok_or(CapError::BadHandle)?;
        if !ct_eq_u32(slot.generation, handle.generation()) || slot_revoked(slot) {
            return Err(CapError::BadHandle);
        }
        let token = slot.token.take().ok_or(CapError::BadHandle)?;
        token.revoke();
        slot.object = None;
        slot.rights = Rights::empty();
        slot.generation = slot.generation.wrapping_add(1);
        Ok(())
    }

    /// Remove `handle` for a transfer after checking `required` and applying
    /// `mask` to its rights.
    ///
    /// The check and the removal happen under one table lock, so a concurrent
    /// `restrict` cannot strip the transfer right between them.
    pub fn detach_checked(
        &mut self,
        handle: Handle,
        required: Rights,
        mask: Rights,
    ) -> Result<(T, Rights, CapToken), CapError> {
        let slot = self
            .slots
            .get_mut(handle.index() as usize)
            .ok_or(CapError::BadHandle)?;
        if !ct_eq_u32(slot.generation, handle.generation()) || slot_revoked(slot) {
            return Err(CapError::BadHandle);
        }
        if !slot.rights.contains(required) {
            return Err(CapError::MissingRight);
        }
        let rights = slot.rights & mask;
        let object = slot.object.take().ok_or(CapError::BadHandle)?;
        let token = slot.token.take().ok_or(CapError::BadHandle)?;
        slot.rights = Rights::empty();
        slot.generation = slot.generation.wrapping_add(1);
        Ok((object, rights, token))
    }

    /// Remove `handle` and hand its object, attenuated rights, and delegation
    /// token to a transfer.
    ///
    /// Returns `None` for a stale or revoked handle.
    pub fn detach(&mut self, handle: Handle) -> Option<(T, Rights, CapToken)> {
        let slot = self.slots.get_mut(handle.index() as usize)?;
        if !ct_eq_u32(slot.generation, handle.generation()) || slot_revoked(slot) {
            return None;
        }
        let object = slot.object.take()?;
        let rights = slot.rights;
        let token = slot.token.take()?;
        slot.rights = Rights::empty();
        slot.generation = slot.generation.wrapping_add(1);
        Some((object, rights, token))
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
        slot.token = None;
        slot.generation = slot.generation.wrapping_add(1);
        true
    }

    /// Remove every live object matching `predicate` and return them.
    ///
    /// Matching slots are cleared, their delegation tokens dropped, and their
    /// generations bumped, so any outstanding raw handle becomes stale. The
    /// caller decides where to drop the returned objects; this is how a
    /// process releases its pipe ends at exit without holding the table lock
    /// while the ring is freed.
    pub fn drain_where<F>(&mut self, mut predicate: F) -> Vec<T>
    where
        F: FnMut(&T) -> bool,
    {
        let mut drained = Vec::new();
        for slot in &mut self.slots {
            let Some(object) = slot.object.take() else {
                continue;
            };
            if predicate(&object) {
                slot.rights = Rights::empty();
                slot.token = None;
                slot.generation = slot.generation.wrapping_add(1);
                drained.push(object);
            } else {
                slot.object = Some(object);
            }
        }
        drained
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

/// Whether a slot has no object or sits in a revoked delegation subtree.
fn slot_revoked<T>(slot: &Slot<T>) -> bool {
    slot.object.is_none() || slot.token.as_ref().is_none_or(|token| token.is_revoked())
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
    fn drain_where_removes_only_matching_handles() {
        let mut table = HandleTable::new();
        let pipe_a = table.insert(Mock(1), Rights::READ);
        let other = table.insert(Mock(2), Rights::WRITE);
        let pipe_b = table.insert(Mock(3), Rights::READ);
        let drained = table.drain_where(|object| object.0 % 2 == 1);
        assert_eq!(drained, alloc::vec![Mock(1), Mock(3)]);
        assert_eq!(table.get(pipe_a), None);
        assert_eq!(table.get(pipe_b), None);
        assert_eq!(table.get(other), Some(&Mock(2)));
        assert_eq!(table.len(), 1);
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
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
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

        #[test]
        fn a_revoked_tree_is_unusable_and_unrelated_caps_survive(
            ops in proptest::collection::vec(0u8..=5u8, 1..64),
        ) {
            let mut table = HandleTable::new();
            let mut live: Vec<(Handle, Rights)> = Vec::new();
            let mut revoked: Vec<Handle> = Vec::new();
            let mut unrelated: Vec<(Handle, Rights)> = Vec::new();

            for op in ops {
                match op % 6 {
                    0 => {
                        let rights = Rights::READ | Rights::WRITE | Rights::DUP;
                        let handle = table.insert(Mock(op as u32), rights);
                        live.push((handle, rights));
                    }
                    1 => {
                        if let Some(&(handle, _)) = live.last() {
                            if let Ok(child) = table.dup(handle, Rights::READ | Rights::DUP) {
                                live.push((child, Rights::READ | Rights::DUP));
                            }
                        }
                    }
                    2 => {
                        if let Some(&(handle, _)) = live.last() {
                            let _ = table.restrict(handle, Rights::READ);
                            if let Some(rights) = table.rights(handle) {
                                if let Some(entry) = live.iter_mut().find(|(h, _)| *h == handle) {
                                    entry.1 = rights;
                                }
                            }
                        }
                    }
                    3 => {
                        if let Some(&(handle, _)) = live.last() {
                            if table.revoke(handle).is_ok() {
                                revoked.push(handle);
                                live.retain(|(h, _)| *h != handle);
                            }
                        }
                    }
                    4 => {
                        let rights = Rights::READ | Rights::DUP;
                        let handle = table.insert(Mock(1000 + op as u32), rights);
                        unrelated.push((handle, rights));
                    }
                    _ => {
                        if let Some(&(handle, _)) = live.last() {
                            if table.drop(handle) {
                                live.retain(|(h, _)| *h != handle);
                            }
                        }
                    }
                }

                for &handle in &revoked {
                    assert_eq!(table.get(handle), None, "revoked handle resolved");
                    assert_eq!(table.rights(handle), None, "revoked handle had rights");
                }
                for &(handle, created) in &unrelated {
                    let current = table.rights(handle).expect("unrelated cap survives");
                    assert!(current.bits() & !created.bits() == 0, "rights grew");
                }
                for &(handle, created) in &live {
                    if let Some(current) = table.rights(handle) {
                        assert!(current.bits() & !created.bits() == 0, "rights grew");
                    }
                }
            }
        }
    }

    #[test]
    fn token_child_is_revoked_with_its_parent() {
        let root = CapToken::root();
        let child = root.child();
        let grandchild = child.child();
        root.revoke();
        assert!(child.is_revoked());
        assert!(grandchild.is_revoked());
    }

    #[test]
    fn explicit_token_tree_revokes_through_the_table() {
        let mut table = HandleTable::new();
        let root_token = CapToken::root();
        let root = table.insert_with_token(Mock(1), Rights::READ, root_token.clone());
        let child = table.insert_with_token(Mock(2), Rights::READ, root_token.child());
        table.revoke(root).expect("revoke");
        assert_eq!(table.get(root), None);
        assert_eq!(table.get(child), None);
    }

    #[test]
    fn revoke_invalidates_the_whole_delegation_subtree() {
        let mut table = HandleTable::new();
        let root = table.insert(Mock(1), Rights::READ | Rights::DUP);
        let child = table.dup(root, Rights::READ | Rights::DUP).expect("child");
        let grandchild = table.dup(child, Rights::READ).expect("grandchild");
        let root_token = table.token(root).expect("root token");
        let child_token = table.token(child).expect("child token");
        let grandchild_token = table.token(grandchild).expect("grandchild token");
        assert_eq!(child_token.parent_id(), Some(root_token.id()));
        assert_eq!(grandchild_token.parent_id(), Some(child_token.id()));
        assert_eq!(root_token.child_count(), 1);
        assert_eq!(child_token.child_count(), 1);
        table.revoke(root).expect("revoke");
        assert!(child_token.is_revoked(), "child token survived revoke");
        assert!(grandchild_token.is_revoked(), "grandchild token survived");
        assert_eq!(table.get(root), None);
        assert_eq!(table.get(child), None);
        assert_eq!(table.get(grandchild), None);
        assert_eq!(table.dup(child, Rights::READ), Err(CapError::BadHandle));
    }

    #[test]
    fn revoking_a_dup_does_not_affect_the_original() {
        let mut table = HandleTable::new();
        let root = table.insert(Mock(1), Rights::READ | Rights::DUP);
        let child = table.dup(root, Rights::READ | Rights::DUP).expect("child");
        table.revoke(child).expect("revoke child");
        assert_eq!(table.get(child), None);
        assert!(table.get(root).is_some());
        assert_eq!(table.rights(root), Some(Rights::READ | Rights::DUP));
    }

    #[test]
    fn a_transferred_child_is_revoked_with_its_sender() {
        let mut sender = HandleTable::new();
        let mut receiver = HandleTable::new();
        let original = sender.insert(Mock(7), Rights::READ | Rights::TRANSFER);
        let (object, rights, token) = sender
            .detach_checked(original, Rights::TRANSFER, Rights::READ)
            .expect("detach");
        let received = receiver.insert_child(object, rights, &token);
        assert!(receiver.get(received).is_some());
        // The sender kept no handle, but its token is the delegation parent.
        token.revoke();
        assert_eq!(receiver.get(received), None);
    }

    #[test]
    fn revoking_after_the_parent_slot_is_dropped_still_kills_children() {
        let mut table = HandleTable::new();
        let root = table.insert(Mock(1), Rights::READ | Rights::DUP);
        let child = table.dup(root, Rights::READ).expect("child");
        let token = table.token(root).expect("token");
        assert!(table.drop(root));
        token.revoke();
        assert_eq!(table.get(child), None);
    }
}
