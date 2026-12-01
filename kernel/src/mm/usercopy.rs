//! Copies between kernel and user memory.
//!
//! The raw loops are naked assembly so every faulting load and store has a
//! precise `.ex_table` entry. When a page fault or general-protection fault hits
//! one of those instructions, the trap handler redirects `RIP` to the fixup,
//! which clears `AC` and returns `len - copied`; the Rust wrapper converts a
//! non-zero remainder into [`UserFault`] (errno `EFAULT` semantics).
//!
//! `STAC`/`CLAC` are only executed when the CPU supports and the kernel enabled
//! SMAP; on a CPU without SMAP the instructions are skipped entirely (executing
//! them would raise `#UD`). Interrupts are disabled around the copy so `AC`
//! cannot leak into an interrupt handler.
//!
//! Pointers are validated before the assembly runs: canonical, inside the low
//! user half, and the whole range below [`USER_SPACE_END`]. A kernel address can
//! therefore never be smuggled in as a user pointer.

use centaur_mm::{VirtAddr, USER_SPACE_END};

use crate::cpu;
use crate::features;

/// A user pointer could not be read or written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserFault;

/// Largest single usercopy accepted.
///
/// Kernel syscall handlers are the only callers and their object sizes are
/// capped well below this (64 KiB channels, 1 MiB ring registrations). The
/// limit is defence in depth against a caller that forwards an unchecked
/// user-supplied length: the byte loop cannot run unbounded or wrap the range
/// arithmetic.
pub const MAX_USER_COPY: usize = 64 * 1024 * 1024;

// Register/stack contract:
//   RDI = kernel destination, RSI = user source, RDX = length, RCX = SMAP flag.
// Returns RAX = number of bytes not copied. Only caller-saved registers are
// clobbered. The `.ex_table` entries pair each faulting memory instruction with
// the shared fixup label.
#[unsafe(naked)]
unsafe extern "C" fn copy_from_user_asm(
    _destination: *mut u8,
    _source: *const u8,
    _length: usize,
    _smap: usize,
) -> usize {
    core::arch::naked_asm!(
        "test rdx, rdx",
        "jz 9f",
        "test rcx, rcx",
        "jz 1f",
        "stac",
        "1:",
        "xor eax, eax",
        "2:",
        "3: mov r8b, [rsi + rax]",
        "4: mov [rdi + rax], r8b",
        "inc rax",
        "cmp rax, rdx",
        "jb 2b",
        "test rcx, rcx",
        "jz 5f",
        "clac",
        "5:",
        "xor eax, eax",
        "ret",
        "6:",
        "test rcx, rcx",
        "jz 7f",
        "clac",
        "7:",
        "sub rdx, rax",
        "mov rax, rdx",
        "ret",
        "9:",
        "xor eax, eax",
        "ret",
        ".pushsection .ex_table,\"a\",@progbits",
        ".balign 8",
        ".quad 3b, 6b",
        ".quad 4b, 6b",
        ".popsection",
    );
}

// Register/stack contract: same as `copy_from_user_asm`, with RDI = user
// destination and RSI = kernel source.
#[unsafe(naked)]
unsafe extern "C" fn copy_to_user_asm(
    _destination: *mut u8,
    _source: *const u8,
    _length: usize,
    _smap: usize,
) -> usize {
    core::arch::naked_asm!(
        "test rdx, rdx",
        "jz 9f",
        "test rcx, rcx",
        "jz 1f",
        "stac",
        "1:",
        "xor eax, eax",
        "2:",
        "3: mov r8b, [rsi + rax]",
        "4: mov [rdi + rax], r8b",
        "inc rax",
        "cmp rax, rdx",
        "jb 2b",
        "test rcx, rcx",
        "jz 5f",
        "clac",
        "5:",
        "xor eax, eax",
        "ret",
        "6:",
        "test rcx, rcx",
        "jz 7f",
        "clac",
        "7:",
        "sub rdx, rax",
        "mov rax, rdx",
        "ret",
        "9:",
        "xor eax, eax",
        "ret",
        ".pushsection .ex_table,\"a\",@progbits",
        ".balign 8",
        ".quad 3b, 6b",
        ".quad 4b, 6b",
        ".popsection",
    );
}

/// Copy `destination.len()` bytes from a user address.
pub fn copy_from_user(destination: &mut [u8], source: u64) -> Result<(), UserFault> {
    let length = destination.len();
    let Some(source) = validate(source, length) else {
        return Err(UserFault);
    };
    if length == 0 {
        return Ok(());
    }
    let flags = cpu::read_flags();
    cpu::disable_interrupts();
    // SAFETY: `source` was validated as a canonical user address whose whole
    // range is below USER_SPACE_END, and `destination` is a live kernel slice.
    // A bad page is caught by the exception table, not by memory corruption.
    let remaining = unsafe {
        copy_from_user_asm(
            destination.as_mut_ptr(),
            source as *const u8,
            length,
            smap_flag(),
        )
    };
    cpu::write_flags(flags);
    if remaining == 0 {
        Ok(())
    } else {
        // The destination may hold a partial copy of attacker-controlled data.
        // Clear the tail so a caller that ignores the error cannot consume
        // stale or partially-initialised bytes.
        let copied = length.saturating_sub(remaining);
        destination[copied..].fill(0);
        Err(UserFault)
    }
}

/// Copy `source` to a user address.
pub fn copy_to_user(destination: u64, source: &[u8]) -> Result<(), UserFault> {
    let length = source.len();
    let Some(destination) = validate(destination, length) else {
        return Err(UserFault);
    };
    if length == 0 {
        return Ok(());
    }
    let flags = cpu::read_flags();
    cpu::disable_interrupts();
    // SAFETY: `destination` was validated as a canonical user address whose
    // whole range is below USER_SPACE_END; `source` is a live kernel slice.
    let remaining =
        unsafe { copy_to_user_asm(destination as *mut u8, source.as_ptr(), length, smap_flag()) };
    cpu::write_flags(flags);
    if remaining == 0 {
        Ok(())
    } else {
        Err(UserFault)
    }
}

/// Copy `destination.len()` bytes from a user address in `space`.
///
/// This is the worker-thread path: it does not depend on the caller's `CR3`,
/// because it resolves every chunk through the owning address space and copies
/// through the physical direct map. The range must be pinned by the caller: a
/// pin blocks `unmap` and `protect`, so a translation cannot change underneath
/// the copy.
pub fn copy_from_space(
    space: &crate::mm::address_space::AddressSpace,
    destination: &mut [u8],
    source: u64,
) -> Result<(), UserFault> {
    let Some(source) = validate(source, destination.len()) else {
        return Err(UserFault);
    };
    let mut offset = 0usize;
    while offset < destination.len() {
        let chunk = chunk_len(source + offset as u64, destination.len() - offset);
        let Some(kernel) = resolve(space, source + offset as u64) else {
            destination[offset..].fill(0);
            return Err(UserFault);
        };
        // SAFETY: `kernel` points at `chunk` readable bytes of direct-mapped
        // physical memory backing the pinned user page, and the destination is
        // a distinct live kernel slice.
        unsafe {
            core::ptr::copy_nonoverlapping(
                kernel as *const u8,
                destination[offset..].as_mut_ptr(),
                chunk,
            );
        }
        offset += chunk;
    }
    Ok(())
}

/// Copy `source` to a user address in `space`. See [`copy_from_space`].
pub fn copy_to_space(
    space: &crate::mm::address_space::AddressSpace,
    destination: u64,
    source: &[u8],
) -> Result<(), UserFault> {
    let Some(destination) = validate(destination, source.len()) else {
        return Err(UserFault);
    };
    let mut offset = 0usize;
    while offset < source.len() {
        let chunk = chunk_len(destination + offset as u64, source.len() - offset);
        let Some(kernel) = resolve(space, destination + offset as u64) else {
            return Err(UserFault);
        };
        // SAFETY: `kernel` points at `chunk` writable bytes of direct-mapped
        // physical memory backing the pinned user page, and `source` is a
        // distinct live kernel slice.
        unsafe {
            core::ptr::copy_nonoverlapping(source[offset..].as_ptr(), kernel, chunk);
        }
        offset += chunk;
    }
    Ok(())
}

/// Bytes that can be copied from `address` without crossing a page boundary.
fn chunk_len(address: u64, remaining: usize) -> usize {
    let page_offset = (address & (centaur_mm::PAGE_SIZE - 1)) as usize;
    (centaur_mm::PAGE_SIZE as usize - page_offset).min(remaining)
}

/// Translate one user address and return its direct-map kernel pointer.
fn resolve(space: &crate::mm::address_space::AddressSpace, address: u64) -> Option<*mut u8> {
    let virtual_address = VirtAddr::try_new(address)?;
    let translation = space.translate(virtual_address)?;
    let kernel = crate::mm::frame::phys_to_virt(translation.physical)?;
    Some(kernel.get() as *mut u8)
}

fn validate(address: u64, length: usize) -> Option<u64> {
    if length > MAX_USER_COPY {
        return None;
    }
    let address = VirtAddr::try_new(address)?;
    if !address.is_user() {
        return None;
    }
    let end = address.get().checked_add(length as u64)?;
    if end > USER_SPACE_END {
        return None;
    }
    Some(address.get())
}

fn smap_flag() -> usize {
    usize::from(features::features().smap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_rejects_kernel_and_overflowing_ranges() {
        assert_eq!(validate(0x1000, 16), Some(0x1000));
        assert_eq!(validate(USER_SPACE_END - 16, 16), Some(USER_SPACE_END - 16));
        assert_eq!(validate(USER_SPACE_END, 0), None);
        assert_eq!(validate(0xFFFF_8000_0000_0000, 8), None);
        assert_eq!(validate(0xFFFF_FFFF_FFFF_FFF8, 16), None);
    }

    #[test]
    fn validation_caps_the_copy_length() {
        assert_eq!(validate(0x1000, MAX_USER_COPY), Some(0x1000));
        assert_eq!(validate(0x1000, MAX_USER_COPY + 1), None);
        assert_eq!(validate(0x1000, usize::MAX), None);
        // The range end is checked with checked arithmetic, not wrapping.
        assert_eq!(validate(USER_SPACE_END - 1, 2), None);
    }
}
