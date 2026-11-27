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
- Phase 1 console and diagnostics: `SpinLock`/`IrqSpinLock`, a full 16550
  serial driver with RX, runtime-filtered `error!`/`warn!`/`info!`/`debug!`/
  `trace!` logging, and a serial + framebuffer console multiplexer.
- Framebuffer text console with PSF1/PSF2 fonts, a cursor, scrolling by row
  copies, and the ANSI SGR subset (reset, bold, 16 foreground/background
  colours).
- Panic handler with a red banner, CPU id, location, frame-pointer backtrace,
  panic-in-panic protection, and QEMU failure exit; `cargo xtask symbolize`
  resolves backtrace addresses. `qtest` now covers a panic case.
- Boot-flow and console/logging book chapters plus ADR-0005 locking strategy.
