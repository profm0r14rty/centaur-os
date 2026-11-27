# 4. Dependency policy

- Status: accepted
- Date: 2026-11-27

## Context

A kernel must audit every dependency for code size, unsafe code, and supply
chain risk. Unrestricted dependencies would make that impossible.

## Decision

- Kernel and userland crates may depend only on `limine` and `bitflags`.
- Host-only dev dependencies are limited to `proptest` and `loom`.
- `xtask` and build scripts use the standard library only, with no external
  crates.
- Anything else requires an explicit ADR and sign-off before it is added.

## Consequences

- The attack surface and code-review burden stay small.
- Missing conveniences (e.g. an error-handling crate) are written by hand in
  `no_std` crates, which is acceptable at this stage.
- New dependencies are rare, deliberate, and documented.
