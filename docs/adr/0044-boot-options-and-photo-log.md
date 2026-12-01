# ADR 0044: Kernel-owned boot options and a photo-readable framebuffer log

- Status: accepted (MG R8.5 implements it)
- Date: 2026-12-01
- Builds on: the console multiplexer (`kernel/src/console.rs`), ADR-0006
  (time sources), ADR-0024 (SMP bring-up)

## Context

R8.5 asks for documented, tested options for console selection, quiet/debug
logging, root selection, MSI/APIC fallbacks, reserved mitigations, and a
framebuffer log that survives a phone photo. Two constraints shape the design:

1. Options such as `nomsi`, `noapic`, and `nox2apic` must be visible before PCI
   and APIC bring-up, but userland does not exist yet. The parser therefore
   lives in the kernel and runs immediately after the framebuffer console is
   attached.
2. Limine's `MP_FLAG_X2APIC` request makes the bootloader enable x2APIC before
   the kernel runs. On KVM, clearing `IA32_APIC_BASE[10]` afterwards faults, so
   a runtime `nox2apic` is impossible while that request is present. The request
   was removed; the kernel already programs x2APIC itself.

## Decision

1. **One early parser, atomic flags.** `bootopts::init` parses the command line
   once and stores flags in atomics. Unknown values are warned about, not fatal.
   `quiet` raises the log level to `Warn`; `debug` lowers it to `Debug` and wins
   when both appear.
2. **Sinks are a mask.** The console keeps `serial_enabled` and `fb_enabled`
   flags. `console=` sets the mask; `debug_write` and the logger honour it.
3. **Photo mode is scaling plus contrast, not a second renderer.** `fb-log`
   sets a 2x glyph scale and a forced white-on-black palette in the existing
   framebuffer console. The cell size, scrolling, cursor, and column count all
   derive from the scale, so no text path is duplicated.
4. **APIC fallbacks are explicit.** `noapic` skips I/O APIC programming and
   rejects ISA IRQ routing; `nox2apic` selects the MMIO local APIC. `nomsi`
   makes `pci::enable_msi` return `None`, so drivers use their polling paths.
5. **`hwinfo` is one query.** The kernel renders a text report from live state
   and exposes it as `INFO_HWINFO`; `hwinfo` is a thin reader. The same renderer
   runs at boot and prints a length marker, so the report cannot silently rot.
6. **Per-case command lines in qtest.** The ISO builder accepts one command-line
   override, letting `bootopts`, `quiet`, `nox2apic`, `nomsi`, and `console-fb`
   each boot with the option under test.

## Consequences

- `nox2apic` works, but SMP bring-up no longer relies on Limine's x2APIC flag.
  Application processors start in xAPIC and `apic::init_ap` moves them to the
  boot CPU's mode. The `smp` qtest covers this.
- `console=fb` makes serial silent. Tests that need markers keep both sinks;
  the `console-fb` case asserts only the exit code.
- `mitigations=` is parsed, reported by `hwinfo`, and otherwise a no-op. It is
  reserved for a future mitigation implementation.
- `hwinfo` output grows with the PCI tree; the tool allocates 8 KiB and the
  kernel rejects a short user buffer rather than truncating a line.
