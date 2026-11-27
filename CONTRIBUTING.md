# Contributing to CentaurOS

Thanks for your interest in CentaurOS.

## Getting started

1. Install the pinned toolchain with `rustup show` (or let `rust-toolchain.toml`
   do it for you) plus the host dependencies: QEMU, OVMF, xorriso, mtools, and
   Limine.
2. Run the gate before submitting anything:

   ```sh
   cargo xtask check
   cargo xtask qtest
   ```

3. Make small, reviewable changes and keep each commit focused.

## Rules of the road

- Kernel and userland crates may only depend on `limine` and `bitflags`; host
  dev dependencies are limited to `proptest` and `loom`.
- No `unwrap`/`expect`/`panic` on any path reachable from user input or
  interrupts.
- Every `unsafe` block is minimal, wrapped in a safe API, and preceded by a
  `// SAFETY:` comment. `unsafe_op_in_unsafe_fn` and
  `clippy::undocumented_unsafe_blocks` are denied.
- Public items carry rustdoc. Non-obvious decisions get an ADR in `docs/adr/`.

## Before opening a pull request

- Run `cargo xtask check` and `cargo xtask qtest` and include real output in
  the PR description.
- Update the relevant mdBook chapter and changelog when behaviour changes.
