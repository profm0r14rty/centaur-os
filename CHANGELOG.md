# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Phase 0 foundation: pinned nightly toolchain, cargo workspace, custom
  `x86_64-centaur-kernel` target, and a bare `chiron` kernel.
- Limine boot integration: serial banner, memory map and HHDM dump, hybrid
  BIOS+UEFI ISO, QEMU runner, and a headless boot smoke test (`qtest`).
- CI (check + boot smoke test) and a docs (mdBook) workflow.
- Architecture decision records and project scaffolding files.
