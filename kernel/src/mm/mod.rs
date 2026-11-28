//! Kernel memory management.
//!
//! Phase 3 builds the real memory subsystem here: physical frames, our own page
//! tables, kernel stacks, the heap, and address spaces. Each submodule is a thin
//! wrapper around a host-tested `centaur-mm` core.

pub mod address_space;
pub mod frame;
pub mod heap;
pub mod paging;
pub mod stack;
pub mod tlb;
pub mod usercopy;
