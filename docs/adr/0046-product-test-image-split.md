# ADR-0046: Product and test images are separate compile-time profiles

- Status: accepted
- Date: 2026-12-05

## Context

The Phase 0 image was a development/test image. Every boot ran the kernel
self-tests, PID 1 executed the userland test suite and exited, qtest hooks were
compiled in unconditionally, and the ISO contained `/etc/interactive`,
`/etc/poweroff`, test fixtures, and test-only utilities. A person who booted the
image could not use it as a product, and it was impossible to prove that a
release image contained no test code.

QEMU qtests, however, still need those hooks: markers, deliberate faults,
`isa-debug-exit`, checkpoints, and the self-test driver.

## Decision

Use compile-time profiles selected by Cargo features and by `xtask`. There is no
runtime switch.

- The default feature set is empty. A product build enables no test feature.
- `selftest` compiles all kernel self-tests, stress runs, phase demos, and the
  `QTEST:` markers. `qtest` implies `selftest` and compiles `isa-debug-exit`
  writes and test-only fault helpers. `checkpoints` enables the allocation-free
  COM1 boot checkpoints and implies `qtest`.
- Every `qtest-*` case feature implies `qtest`, so a test case cannot
  accidentally omit the common self-test code.
- `centaur-init` has a `selftest` feature. Product images compile
  `product.rs`; test images compile `selftest.rs`, the legacy PID 1 test
  driver. The two modules are mutually exclusive.
- `centaur-utils` has a `selftest` feature for markers in shared tools.
  Test-only binaries declare `required-features = ["selftest"]`, so a product
  build cannot emit them.
- `cargo xtask iso` builds the product image. `cargo xtask iso --test` builds
  the test image; `--features` implies `--test`. Ordinary `qtest` cases build a
  test image; the P0.3 product cases are the explicit exception and build the
  product ISO. `release` and `run` build product images.
- `cargo xtask product-check`, also part of `check`, builds the kernel and
  product userland in isolated target directories (debug and release) and
  rejects any artifact containing `QTEST:`, qtest/self-test symbols,
  `isa_debug_exit`, `BOOTSTEP`, or `BENCH:`, or any feature graph that enables
  `selftest`, `qtest-*`, `checkpoints`, or `lockdep`.

## Consequences

- A product image has no test markers, test syscall queries, test fault hooks,
  `/etc/interactive`, `/etc/poweroff`, or test utilities.
- The test image keeps the existing qtest behaviour by explicitly enabling
  `selftest` and `checkpoints`.
- A panic in a product kernel prints the banner and halts; only a qtest build
  writes the QEMU debug-exit port.
- Product-check is authoritative: a new ungated marker or test path fails the
  normal `cargo xtask check` gate, not just review.
- Build time increases because product-check compiles both profiles in fresh
  target directories. This is the price of a mechanically enforced boundary.
- The product PID 1 becomes the boot-configuration path. This ADR only records
  the profile boundary; the `/etc/boot.toml` service manager is the next
  micro-goal.
