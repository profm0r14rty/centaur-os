//! Exception fixup table lookup.
//!
//! The assembly copy routines emit pairs of `(faulting_instruction,
//! fixup_handler)` addresses into `.ex_table`. The linker script keeps those
//! pairs inside `.rodata` and exports `__ex_table_start`/`__ex_table_end`.
//! [`lookup`] linearly scans the small table; a hit redirects the faulting
//! `RIP` to the fixup instead of panicking.

use core::ptr;

// Symbols emitted by `kernel/linker.ld`.
extern "C" {
    static __ex_table_start: u8;
    static __ex_table_end: u8;
    static __text_start: u8;
    static __text_end: u8;
}

/// Size of one `(fault, handler)` pair.
const ENTRY_SIZE: u64 = 16;

/// Return the fixup handler for a faulting instruction, if one exists.
///
/// The handler must point inside the kernel `.text`; a corrupt table cannot
/// redirect execution into data or user memory.
pub fn lookup(faulting_rip: u64) -> Option<u64> {
    // SAFETY: taking the addresses of linker-defined symbols is valid.
    let (start, end, text_start, text_end) = unsafe {
        (
            &__ex_table_start as *const u8 as u64,
            &__ex_table_end as *const u8 as u64,
            &__text_start as *const u8 as u64,
            &__text_end as *const u8 as u64,
        )
    };
    if end <= start {
        return None;
    }
    let mut entry = start;
    while entry + ENTRY_SIZE <= end {
        // SAFETY: `entry` walks the linked `.ex_table` range, which is 8-byte
        // aligned by the linker script, and stays within `[start, end)`.
        let (fault, handler) = unsafe {
            (
                ptr::read_unaligned(entry as *const u64),
                ptr::read_unaligned((entry + 8) as *const u64),
            )
        };
        if fault == faulting_rip {
            if handler >= text_start && handler < text_end {
                return Some(handler);
            }
            return None;
        }
        entry += ENTRY_SIZE;
    }
    None
}

/// Number of fixup entries, for diagnostics.
pub fn len() -> usize {
    // SAFETY: symbol addresses as above.
    let (start, end) = unsafe {
        (
            &__ex_table_start as *const u8 as u64,
            &__ex_table_end as *const u8 as u64,
        )
    };
    if end <= start {
        0
    } else {
        ((end - start) / ENTRY_SIZE) as usize
    }
}
