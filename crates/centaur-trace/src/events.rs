//! Compile-time Hoofprint event ids and their `.hoofprint` name table.
//!
//! The numeric ids are part of the stable tracing ABI. Append new events; never
//! renumber an existing one, because a crash log or a saved trace keeps the
//! numeric id and resolves the name separately.
//!
//! The name table is emitted into the `.hoofprint` output section. The kernel
//! linker script keeps the section and exports `__hoofprint_start` /
//! `__hoofprint_end`, so the tracing control syscall can enumerate names
//! without a separate registry or allocation.

use crate::EventId;

/// A name record in the `.hoofprint` section.
#[repr(C)]
pub struct EventMeta {
    /// Numeric event id.
    pub id: u16,
    /// Reserved padding (zero).
    pub reserved: u16,
    /// Event name, NUL-free and at most 31 bytes in userland-facing dumps.
    pub name: &'static str,
}

impl EventMeta {
    const fn new(id: EventId, name: &'static str) -> Self {
        Self {
            id: id.raw(),
            reserved: 0,
            name,
        }
    }
}

/// A thread was switched in. `a` = outgoing thread id, `b` = incoming thread
/// id, `c` = incoming scheduling class.
pub const CONTEXT_SWITCH: EventId = EventId::new(1);
/// A system call entered the kernel. `a` = syscall number, `b` = argument 0
/// low word, `c` = calling CPU's thread id low word.
pub const SYSCALL_ENTER: EventId = EventId::new(2);
/// A system call returned. `a` = syscall number, `b` = signed result low
/// word, `c` = signed result high word.
pub const SYSCALL_EXIT: EventId = EventId::new(3);
/// An interrupt vector was dispatched. `a` = vector, `b` = error code,
/// `c` = interrupted CS.
pub const IRQ: EventId = EventId::new(4);
/// A page fault was handled. `a` = CR2 low word, `b` = error code,
/// `c` = faulting RIP low word.
pub const PAGE_FAULT: EventId = EventId::new(5);
/// The slab allocator returned a block. `a` = size class index,
/// `b` = pointer low word, `c` = number of pages backing the allocation.
pub const SLAB_ALLOC: EventId = EventId::new(6);
/// The slab allocator released a block. `a` = size class index,
/// `b` = pointer low word, `c` = 0.
pub const SLAB_FREE: EventId = EventId::new(7);
/// A ring submission batch entered the kernel. `a` = SQE count,
/// `b` = wait flag, `c` = ring id low word.
pub const RING_SUBMIT: EventId = EventId::new(8);
/// A ring completion was published. `a` = completion count,
/// `b` = ring id low word, `c` = 0.
pub const RING_COMPLETE: EventId = EventId::new(9);
/// A network frame was received. `a` = frame length, `b` = protocol,
/// `c` = destination port or ICMP type.
pub const NET_RX: EventId = EventId::new(10);
/// A network frame was transmitted. `a` = frame length, `b` = protocol,
/// `c` = source port or ICMP type.
pub const NET_TX: EventId = EventId::new(11);
/// A block-device read started. `a` = starting LBA low word,
/// `b` = block count, `c` = device index.
pub const DISK_READ: EventId = EventId::new(12);
/// A block-device write started. `a` = starting LBA low word,
/// `b` = block count, `c` = device index.
pub const DISK_WRITE: EventId = EventId::new(13);
/// Tracing was enabled. `a` = previous state, `b` = 0, `c` = 0.
pub const TRACE_ON: EventId = EventId::new(14);
/// Tracing was disabled. `a` = previous state, `b` = 0, `c` = 0.
pub const TRACE_OFF: EventId = EventId::new(15);
/// The panic path was entered. `a` = 1, `b` = 0, `c` = 0.
pub const PANIC: EventId = EventId::new(16);
/// The boot splash started drawing. `a` = TSC, `b` = width, `c` = height.
pub const SPLASH_START: EventId = EventId::new(17);
/// The boot splash finished its final milestone. `a` = TSC, `b` = measured
/// draw cycles low word, `c` = milestone count.
pub const SPLASH_END: EventId = EventId::new(18);

/// Every registered event name, in `.hoofprint`.
#[used]
#[link_section = ".hoofprint"]
pub static EVENT_TABLE: [EventMeta; 18] = [
    EventMeta::new(CONTEXT_SWITCH, "context_switch"),
    EventMeta::new(SYSCALL_ENTER, "syscall_enter"),
    EventMeta::new(SYSCALL_EXIT, "syscall_exit"),
    EventMeta::new(IRQ, "irq"),
    EventMeta::new(PAGE_FAULT, "page_fault"),
    EventMeta::new(SLAB_ALLOC, "slab_alloc"),
    EventMeta::new(SLAB_FREE, "slab_free"),
    EventMeta::new(RING_SUBMIT, "ring_submit"),
    EventMeta::new(RING_COMPLETE, "ring_complete"),
    EventMeta::new(NET_RX, "net_rx"),
    EventMeta::new(NET_TX, "net_tx"),
    EventMeta::new(DISK_READ, "disk_read"),
    EventMeta::new(DISK_WRITE, "disk_write"),
    EventMeta::new(TRACE_ON, "trace_on"),
    EventMeta::new(TRACE_OFF, "trace_off"),
    EventMeta::new(PANIC, "panic"),
    EventMeta::new(SPLASH_START, "splash_start"),
    EventMeta::new(SPLASH_END, "splash_end"),
];

/// Resolve a numeric id to its registered name.
///
/// Linear over sixteen entries; this only runs off the hot path (crash dumps
/// and the trace tool), so a binary search or a hash would be noise.
pub fn name_of(id: u16) -> Option<&'static str> {
    EVENT_TABLE
        .iter()
        .find(|entry| entry.id == id)
        .map(|entry| entry.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_nonzero() {
        let mut seen = [false; 64];
        for entry in EVENT_TABLE.iter() {
            assert_ne!(entry.id, 0);
            let index = entry.id as usize;
            assert!(index < seen.len());
            assert!(!seen[index], "duplicate event id {}", entry.id);
            seen[index] = true;
        }
    }

    #[test]
    fn names_resolve_and_are_short() {
        for entry in EVENT_TABLE.iter() {
            assert_eq!(name_of(entry.id), Some(entry.name));
            assert!(!entry.name.is_empty());
            assert!(entry.name.len() < 32);
            assert!(!entry.name.contains('"') && !entry.name.contains('\\'));
        }
        assert_eq!(name_of(0xFFFF), None);
    }

    #[test]
    fn metadata_has_stable_layout() {
        assert_eq!(core::mem::size_of::<EventMeta>(), 24);
        assert_eq!(core::mem::align_of::<EventMeta>(), 8);
    }
}
