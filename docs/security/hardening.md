# Kernel hardening

This chapter describes the protections built into the current kernel and how
each one is verified. None of them replace fixing bugs; they are layers that
make a bug harder to turn into a compromise.

## KASLR

The kernel is linked as a static position-independent executable (`ET_DYN`)
with a `PT_DYNAMIC` segment. Limine reads the relocation tables, applies a
random 4 KiB-aligned slide, and relocates every absolute pointer (vtables,
jump tables, linker symbols) before entering `_start`. The image is therefore
loaded at a different virtual (and physical) base on each boot.

- The slide is applied by the bootloader, not by a self-relocator.
- Linker symbols such as `__text_start` are relocated by Limine, so section
  permissions are computed from the live addresses.
- The kernel never prints its base in a production build. Debug builds print
  `kaslr: kernel base ...`; the `qtest-kaslr` test build prints a
  `QTEST: kaslr base=` marker and exits immediately.

Verification: `cargo xtask qtest --case kaslr` boots the same ISO twice and
requires the two bases to differ.

Limitations: KASLR is not integrity protection, and a local attacker can read
the physical load address through side channels. It raises the cost of a
blind ROP-style attack, nothing more.

## Stack protection

The kernel is built with `-Z stack-protector=strong`. On this freestanding
target rustc emits calls to `__stack_chk_guard` and `__stack_chk_fail`; the
kernel supplies both in `kernel/src/stackprot.rs`.

- The canary is seeded from the TSC before the first protected frame and
  reseeded from the ChaCha20 CSPRNG once it exists.
- The canary is per boot, not per thread; a leak of one thread's canary helps
  an attacker on the same boot, but not the next.
- `__stack_chk_fail` panics with a clear message. A canary mismatch means a
  stack buffer overflow already happened, so recovery is not attempted.

Verification: `QTEST: stack canary ok` at boot; the symbol is present in the
release ELF and every protected function checks it.

## CPU protection bits

At boot the kernel enables, when CPUID advertises them:

- `EFER.NXE` — honour the NX bit;
- `CR0.WP` — read-only pages are read-only for ring 0 too;
- `CR4.SMEP` — no ring-0 execution of user pages;
- `CR4.SMAP` — no ring-0 data access to user pages unless `AC` is set;
- `CR4.UMIP` — block `SGDT`/`SIDT`/`SLDT`/`STR` in ring 3.

SMAP is handled by explicit `STAC`/`CLAC` around `copy_from_user` and
`copy_to_user`; the trap entry clears `AC` so it cannot leak into an interrupt
handler. APs mirror the BSP's bits before running kernel code.

## Negative tests

`cargo xtask qtest --case negative` builds with `qtest-negative` and runs on
`-cpu max` so SMEP and SMAP exist. Every probe must fault:

| Probe | Expected fault |
|---|---|
| write one byte to `.rodata` | `#PF`, present + write |
| read a user page without `STAC` | `#PF`, present + user |
| call a user page from ring 0 | `#PF`, present + user + instruction fetch |
| call a heap page | `#PF`, present + instruction fetch (NX) |
| ring-3 load from a kernel address | `#PF`, user; process killed with SIGSEGV |
| ring-3 walk down the stack into its guard page | `#PF`, user; process killed with SIGSEGV |

The first four use an `.ex_table` fixup or an armed instruction-fetch hook to
return to the test; the last two require the kernel to kill the process rather
than panic, which is also the correct production behaviour for a user fault.

## Memory hygiene

- Frames are zeroed **on allocation** and **on free**. The free-time zeroing
  runs inside the allocator lock (`free_with`), so a concurrent allocation
  cannot observe the frame half-erased.
- Freed heap blocks are poisoned in debug builds and red-zoned.
- Kernel stacks have guard pages; user stacks have an unmapped guard page
  below the VMA.
- Usercopy validates canonical low-half addresses, the whole range below
  `USER_SPACE_END`, a 64 MiB maximum, and clears the destination tail when a
  copy faults part-way.

## Usercopy

The copy loops are naked assembly with one `.ex_table` entry per faulting
instruction. A fault redirects `RIP` to a fixup that clears `AC` and returns
the number of bytes not copied; the wrapper reports `EFAULT`. The destination
tail is zeroed on a partial `copy_from_user`, so a caller that ignores the
error cannot consume attacker-controlled partial data.

## Constant-time comparison

`centaur-sec` provides `ct_eq`, `ct_eq_u32`, and `ct_eq_u64`. Capability
generation comparisons use `ct_eq_u32`. There are no passwords or long-lived
authentication secrets in the current tree; future authentication must use
`centaur-sec` rather than `==`.

## Unsafe inventory

`cargo xtask audit-unsafe` scans every Rust source tree except the host tool,
counts `unsafe` blocks/impls/items per module, and fails if any block or impl
lacks a preceding `SAFETY:` comment. It writes
[`unsafe-inventory.md`](unsafe-inventory.md).

## What is not covered

See [the threat model](threat-model.md#what-centauros-does-not-defend-against)
for the full list. The short version: no IOMMU, no code signing, no
filesystem encryption, no network authentication, and only partial
speculative-execution mitigations.
