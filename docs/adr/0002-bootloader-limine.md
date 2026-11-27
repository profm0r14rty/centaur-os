# 2. Bootloader: Limine

- Status: accepted
- Date: 2026-11-27

## Context

A kernel needs a bootloader to load it, set up long mode and paging, and hand
over machine state (memory map, framebuffer, ACPI tables, modules). Writing our
own bootloader is out of scope and error-prone. GRUB's Multiboot protocol is
under-specified and its UEFI support is limited.

## Decision

Use [Limine](https://limine-bootloader.org/) as the bootloader, via its native
boot protocol and the `limine` Rust crate. The kernel declares its requests
(base revision, framebuffer, memory map, HHDM, RSDP, executable address,
modules) in a `.requests` linker section that Limine scans and fills in.

We pin a specific Limine release (v12.11.1) and verify its checksum in CI and
when building locally, so boot behaviour is reproducible.

## Consequences

- Bootloader development is eliminated; we consume a well-tested, maintained
  bootloader.
- BIOS and UEFI boot both work through one hybrid ISO.
- The kernel's request layout (start marker, requests, end marker, all KEEP'd
  in `.data`) is part of the Limine contract and must not be reordered.
- Limine (and its `limine` crate) becomes a hard dependency.
