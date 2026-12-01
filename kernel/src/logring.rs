//! Bounded kernel log ring.
//!
//! While the boot splash owns the framebuffer the text console is suppressed.
//! Logger records still go to serial, and this ring keeps the newest records so
//! `logcat` can print what scrolled past (or what was hidden behind the
//! splash). The ring is allocated statically, never grows, and overwrites the
//! oldest record when full.

use centaur_lock::IrqSpinLock;

/// Bytes retained per record. A record longer than this is truncated with an
/// ellipsis marker.
const RECORD_BYTES: usize = 224;
/// Number of records retained.
const RECORDS: usize = 64;
/// Marker appended to a truncated record.
const ELLIPSIS: &[u8] = b"...\n";

struct Entry {
    len: u16,
    data: [u8; RECORD_BYTES],
}

impl Entry {
    const EMPTY: Self = Self {
        len: 0,
        data: [0; RECORD_BYTES],
    };
}

struct LogRing {
    entries: [Entry; RECORDS],
    next: u64,
}

impl LogRing {
    const fn new() -> Self {
        Self {
            entries: [Entry::EMPTY; RECORDS],
            next: 0,
        }
    }

    fn push(&mut self, text: &str) {
        let slot = (self.next as usize) & (RECORDS - 1);
        let entry = &mut self.entries[slot];
        let bytes = text.as_bytes();
        let length = bytes.len().min(RECORD_BYTES);
        entry.data[..length].copy_from_slice(&bytes[..length]);
        if bytes.len() > RECORD_BYTES {
            let marker = ELLIPSIS.len().min(RECORD_BYTES);
            entry.data[RECORD_BYTES - marker..].copy_from_slice(&ELLIPSIS[..marker]);
            entry.len = RECORD_BYTES as u16;
        } else {
            entry.len = length as u16;
        }
        self.next = self.next.wrapping_add(1);
    }

    fn copy_out(&self, destination: &mut [u8]) -> usize {
        let available = self.next.min(RECORDS as u64) as usize;
        let first = (self.next as usize).saturating_sub(available) & (RECORDS - 1);
        let mut written = 0usize;
        for index in 0..available {
            let slot = (first + index) & (RECORDS - 1);
            let entry = &self.entries[slot];
            let length = usize::from(entry.len).min(RECORD_BYTES);
            let room = destination.len().saturating_sub(written);
            let copy = length.min(room);
            if copy != 0 {
                destination[written..written + copy].copy_from_slice(&entry.data[..copy]);
                written += copy;
            }
            if copy < length {
                break;
            }
        }
        written
    }
}

static RING: IrqSpinLock<LogRing> = IrqSpinLock::new(LogRing::new());

/// Append one complete record, overwriting the oldest when full.
pub fn push(text: &str) {
    if text.is_empty() {
        return;
    }
    RING.lock().push(text);
}

/// Copy the surviving records, oldest first, into `destination`.
///
/// Returns the number of bytes written. The caller can detect truncation by
/// comparing the result with the ring's [`used`] length.
pub fn copy_out(destination: &mut [u8]) -> usize {
    RING.lock().copy_out(destination)
}

/// Total bytes currently held in the ring.
pub fn used() -> usize {
    let ring = RING.lock();
    let available = ring.next.min(RECORDS as u64) as usize;
    (0..available)
        .map(|index| {
            let first = (ring.next as usize).saturating_sub(available) & (RECORDS - 1);
            usize::from(ring.entries[(first + index) & (RECORDS - 1)].len)
        })
        .sum()
}
