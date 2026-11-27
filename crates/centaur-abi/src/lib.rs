//! Application binary interface (ABI) shared between the Chiron kernel and
//! whatever userland CentaurOS eventually ships.
//!
//! Keeping these definitions in a tiny, dependency-free crate lets both the
//! kernel and future userland link against the same constants and types, and
//! lets the ABI surface be unit-tested on the host.

#![no_std]

/// The ABI version, bumped whenever the kernel/user boundary changes.
pub const ABI_VERSION: u32 = 1;

#[cfg(test)]
mod tests {
    use super::ABI_VERSION;

    #[test]
    fn abi_version_is_nonzero() {
        assert_ne!(ABI_VERSION, 0);
    }
}
