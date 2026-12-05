//! Shared test budgets for both ordinary and Miri runs.
//!
//! This file is included with `#[path = "../../test-config.rs"]` from the
//! crates that need it, so it adds no crate dependency (ADR-0004 keeps the
//! workspace dependency set deliberately tiny).
//!
//! Miri is roughly two orders of magnitude slower than native execution. The
//! full property and loop budgets stay in place for normal test runs; under
//! Miri they are cut to a size that still exercises the same code paths but
//! finishes inside the 15-minute `ci-miri-fast` budget.
#![allow(dead_code)] // each includer uses a different subset

/// Property-test cases: full budget normally, a small budget under Miri.
pub const fn proptest_cases(full: u32) -> u32 {
    if cfg!(miri) && full > 8 {
        8
    } else {
        full
    }
}

/// Collection/property sizes (for example `0..512` vectors).
pub const fn proptest_size(full: usize) -> usize {
    if cfg!(miri) && full > 64 {
        64
    } else {
        full
    }
}

/// Explicit test loops (for example a 10 000-iteration stress run).
pub const fn iterations(full: usize) -> usize {
    if cfg!(miri) && full > 64 {
        64
    } else {
        full
    }
}

/// Page/entry counts used by paging and bitmap tests.
pub const fn entries(full: usize) -> usize {
    if cfg!(miri) && full > 32 {
        32
    } else {
        full
    }
}
