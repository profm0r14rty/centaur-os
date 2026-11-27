# CentaurOS

CentaurOS is a from-scratch x86-64 operating system. The kernel is called
**Chiron** and is written in Rust (`no_std`) with a small amount of assembly,
booted by [Limine](https://limine-bootloader.org/).

The project is organised as a cargo workspace:

- `kernel/` — the Chiron kernel crate.
- `crates/` — host-testable `no_std` logic crates (currently `centaur-abi`).
- `xtask/` — build, test, and run tooling.

This book documents the design decisions, architecture, and behaviour of the
system as it evolves. See `docs/adr/` for architecture decision records.
