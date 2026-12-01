//! I/O APIC set and global-system-interrupt (GSI) routing.
//!
//! Firmware may describe more than one I/O APIC. Each covers a contiguous range
//! of GSIs starting at its `gsi_base`; the next I/O APIC's base ends the range.
//! This module keeps the MADT entries sorted and answers the two questions the
//! kernel actually asks: which I/O APIC owns a GSI, and which redirection entry
//! (pin) inside it corresponds to that GSI.
//!
//! The number of redirection entries is a runtime property read from the
//! I/O APIC's version register, so [`IoApicSet::locate`] only performs the
//! address split; the caller validates the pin before writing it.

/// Maximum number of I/O APICs retained from the MADT.
pub const MAX_IOAPICS: usize = 8;

/// One I/O APIC description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoApic {
    /// I/O APIC id.
    pub id: u8,
    /// Physical base address of the register window.
    pub address: u64,
    /// First global system interrupt handled here.
    pub gsi_base: u32,
}

/// A sorted set of I/O APICs.
#[derive(Clone, Copy, Debug)]
pub struct IoApicSet {
    entries: [Option<IoApic>; MAX_IOAPICS],
    len: usize,
}

impl IoApicSet {
    /// An empty set.
    pub const fn empty() -> Self {
        Self {
            entries: [None; MAX_IOAPICS],
            len: 0,
        }
    }

    /// Insert one I/O APIC, keeping the set sorted by base.
    ///
    /// Rejects a zero address, a duplicate id or base, and a full table.
    /// Returns `false` without modifying the set in those cases.
    pub fn push(&mut self, ioapic: IoApic) -> bool {
        if ioapic.address == 0 || self.len == MAX_IOAPICS {
            return false;
        }
        for entry in self.entries[..self.len].iter().flatten() {
            if entry.id == ioapic.id || entry.gsi_base == ioapic.gsi_base {
                return false;
            }
        }
        let position = self.entries[..self.len]
            .iter()
            .position(|entry| entry.is_some_and(|existing| existing.gsi_base > ioapic.gsi_base))
            .unwrap_or(self.len);
        self.entries
            .copy_within(position..self.len, position.saturating_add(1));
        self.entries[position] = Some(ioapic);
        self.len += 1;
        true
    }

    /// Number of I/O APICs.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the set is empty.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// One entry by sorted index.
    pub fn get(&self, index: usize) -> Option<IoApic> {
        self.entries.get(index).copied().flatten()
    }

    /// Iterate in ascending GSI-base order.
    pub fn iter(&self) -> impl Iterator<Item = IoApic> + '_ {
        self.entries[..self.len].iter().flatten().copied()
    }

    /// Find the I/O APIC that owns `gsi` and the pin inside it.
    ///
    /// The returned index is stable for the lifetime of the set and can be used
    /// to look up the mapping and the redirection-entry count.
    pub fn locate(&self, gsi: u32) -> Option<(usize, u32)> {
        let mut found = None;
        for (index, entry) in self.entries[..self.len].iter().enumerate() {
            let Some(ioapic) = entry else {
                continue;
            };
            if gsi >= ioapic.gsi_base {
                found = Some((index, gsi - ioapic.gsi_base));
            } else {
                break;
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apic(id: u8, base: u32) -> IoApic {
        IoApic {
            id,
            address: 0xFEC0_0000 + u64::from(id) * 0x1000,
            gsi_base: base,
        }
    }

    #[test]
    fn inserts_out_of_order_and_sorts_by_base() {
        let mut set = IoApicSet::empty();
        assert!(set.push(apic(2, 24)));
        assert!(set.push(apic(0, 0)));
        assert!(set.push(apic(1, 16)));
        let bases: std::vec::Vec<u32> = set.iter().map(|entry| entry.gsi_base).collect();
        assert_eq!(bases, [0, 16, 24]);
        assert_eq!(set.len(), 3);
    }

    #[test]
    fn locates_the_owner_and_pin() {
        let mut set = IoApicSet::empty();
        set.push(apic(0, 0));
        set.push(apic(1, 24));
        assert_eq!(set.locate(0), Some((0, 0)));
        assert_eq!(set.locate(23), Some((0, 23)));
        assert_eq!(set.locate(24), Some((1, 0)));
        assert_eq!(set.locate(40), Some((1, 16)));
    }

    #[test]
    fn rejects_gsis_below_the_first_base() {
        let mut set = IoApicSet::empty();
        set.push(apic(0, 16));
        assert_eq!(set.locate(0), None);
        assert_eq!(set.locate(16), Some((0, 0)));
        assert_eq!(set.locate(u32::MAX), Some((0, u32::MAX - 16)));
    }

    #[test]
    fn rejects_duplicates_zero_addresses_and_overflow() {
        let mut set = IoApicSet::empty();
        assert!(!set.push(IoApic {
            id: 0,
            address: 0,
            gsi_base: 0
        }));
        assert!(set.push(apic(0, 0)));
        assert!(!set.push(apic(0, 16))); // duplicate id
        assert!(!set.push(apic(1, 0))); // duplicate base

        for id in 1..MAX_IOAPICS as u8 {
            assert!(set.push(apic(id, u32::from(id) * 16)));
        }
        assert_eq!(set.len(), MAX_IOAPICS);
        assert!(!set.push(apic(MAX_IOAPICS as u8, 0x1000)));
    }

    #[test]
    fn locate_uses_the_last_base_below_the_gsi() {
        let mut set = IoApicSet::empty();
        set.push(apic(0, 0));
        set.push(apic(1, 24));
        set.push(apic(2, 48));
        assert_eq!(set.locate(30), Some((1, 6)));
        assert_eq!(set.locate(48), Some((2, 0)));
        assert_eq!(set.locate(1000), Some((2, 952)));
    }
}
