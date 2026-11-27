# Boot flow

CentaurOS boots through [Limine](https://limine-bootloader.org/). Limine is
responsible for entering 64-bit long mode, setting up paging, loading the
kernel ELF, and providing a stack. The Chiron kernel never runs in 32-bit mode
and does not contain a bootloader of its own.

## The handoff

`kernel/linker.ld` links the kernel at `0xffffffff80000000` and exports
`_start` as the ELF entry point. Limine jumps to `_start` with:

- a valid kernel stack,
- paging enabled and the higher-half direct map (HHDM) installed,
- all `limine` requests below filled in.

Rust has no C runtime here: the target is `panic = "abort"`, the kernel is
`#![no_std]`, and `_start` never returns.

## Requests

The kernel declares its Limine requests in `.requests*` sections. `KEEP()` in
the linker script keeps them alive even with `--gc-sections`:

| Request | Purpose |
| --- | --- |
| `BaseRevision` | Verify the bootloader protocol version. |
| `Framebuffer` | Obtain a linear framebuffer for the console. |
| `Memmap` | Enumerate usable and reserved physical memory. |
| `Hhdm` | Learn the direct-map offset for physical addresses. |
| `Rsdp` | ACPI root pointer for later phases. |
| `ExecutableAddress` | Kernel physical/virtual base for diagnostics. |
| `Modules` | Boot modules (unused in Phase 1). |

Requests are ordinary `static`s placed between the start and end markers, so
the compiler cannot reorder them out of the scanned region.

## `_start` to `kmain`

1. `_start` records the current stack pointer with
   `cpu::init_stack_bounds()`. The panic tracer uses this value as the upper
   bound of its frame-pointer walk.
2. `_start` calls `kmain`.
3. `kmain` initialises COM1, validates the Limine framebuffer, installs the
   console multiplexer, and registers the logging sink.
4. The kernel logs the banner, framebuffer geometry, HHDM offset, and memory
   map.
5. In a normal boot it prints `QTEST: boot ok`, pokes the QEMU
   `isa-debug-exit` device (a no-op outside qtest), and halts with interrupts
   disabled. With the `qtest-panic` feature it panics instead.

## QEMU smoke tests

`cargo xtask qtest` runs two cases:

- `normal`: expects the `QTEST: boot ok` marker and QEMU exit code 33.
- `panic`: builds with `--features qtest-panic`; expects the panic and backtrace
  markers and QEMU exit code 35.

Both use UEFI (OVMF), `isa-debug-exit` at I/O port `0xf4`, and TCG so the test
does not require KVM. The exit codes are `(value << 1) | 1`, which is why the
kernel writes `0x10` for success and `0x11` for failure.
