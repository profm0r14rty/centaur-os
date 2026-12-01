# ADR 0041: `_S5` by shape, not by interpreter; multi-I/O-APIC routing

- Status: accepted (MG R8.2 implements it)
- Date: 2026-12-01
- Builds on: ADR-0012 (PCIe ECAM and MSI), ADR-0040 (guarded MMIO mappings)

## Context

Two ACPI details blocked a clean shutdown and correct interrupt routing on
non-QEMU hardware:

1. `SLP_TYP` is firmware data, not an architecture constant. QEMU's ICH9 uses
   `0`, real boards conventionally use `5`, and the value lives in the DSDT as
   `Name (_S5, Package (0x02) { a, b })`. The kernel previously tried `5` then
   `0`, which works on the machines it was tested on and guesses elsewhere.
2. The MADT may describe more than one I/O APIC. The kernel stored only the
   first, so a GSI above that I/O APIC's range was silently treated as an ISA
   IRQ number on the wrong chip.

Writing an AML interpreter is out of proportion to either problem: it needs a
namespace, opcode decoding for control flow and references, and a much larger
trust boundary in the firmware-input path.

## Decision

1. **Scan for one shape.** `centaur_acpi::find_s5` searches the DSDT for
   `NameOp` + `_S5_` + a `Package`/`VarPackage`, then decodes the `PkgLength`,
   the element count, and up to two integer constants. It does not build a
   namespace, resolve references, execute methods, or follow aliases. Anything
   that does not match exactly is ignored and `power::shutdown` keeps the
   conventional candidates. The scanner is host-tested with synthetic AML,
   including strings that merely contain `_S5`, root-prefixed names, wide
   packages, and truncated input.
2. **Prefer `X_DSDT`.** The FADT parser reads both the 32-bit `DSDT` and the
   ACPI 2.0 `X_DSDT` GAS, preferring the latter when it names memory. The kernel
   validates the DSDT header and checksum before scanning it.
3. **Sort the I/O APICs.** `centaur_acpi::IoApicSet` keeps MADT entries sorted
   by GSI base and answers `(owner, pin)` for a GSI. The pin is validated
   against the runtime redirection-entry count from the version register.
4. **Respect the 8-bit destination.** An I/O APIC RTE can name only APIC ids
   `0..=254`. An x2APIC id above that is logged and the entry stays masked
   rather than being written truncated. IPIs use the full 32-bit x2APIC
   destination; the xAPIC path rejects ids that do not fit.

## Consequences

- Shutdown uses firmware's sleep type on hardware the author never booted, with
  the old guesses as fallbacks. A wrong guess can no longer be caused by an
  interpreter bug because there is no interpreter.
- Firmware that defines `_S5` through an alias, inside a method, or with a
  non-constant element falls back to `5`/`0`. This is logged, not silently
  guessed.
- Platforms with a boot CPU whose x2APIC id exceeds 254 lose I/O APIC interrupt
  delivery until interrupt remapping exists. The local APIC timer and IPIs are
  unaffected, so the machine still boots.
- Multi-I/O-APIC support is host-tested as data transformation; QEMU exposes a
  single I/O APIC, so the guest test only exercises the one-chip path.

## Alternatives

- **Full AML interpreter**: rejected for size and attack surface.
- **Hard-code 5 with a QEMU special case**: rejected because it is what the
  kernel already did and it is wrong on both ends of the range.
- **Read `/proc/acpi`-style firmware files**: not available before an OS exists.
