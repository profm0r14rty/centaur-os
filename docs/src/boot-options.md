# Boot options

The Limine entry passes a command line. Chiron parses it once, early in
`kmain_after_switch` (`kernel/src/bootopts.rs`), before ACPI, APIC, PCI, and the
file system consult any flag. Unknown options are ignored with a warning so a
typo cannot stop the boot.

| Option | Effect |
| --- | --- |
| `console=serial` | logs and `debug_write` go to COM1 only |
| `console=fb` / `console=framebuffer` | framebuffer only |
| `console=both` / `console=all` | both sinks (default) |
| `quiet` | suppress `info` and `debug` records |
| `debug` | enable `debug` records; wins over `quiet` |
| `root=NAME` | root device: `virtio`, `nvme`, `ahci`/`sata` (`disk` is the virtio alias) |
| `snapshot=NAME` | CentaurFS rollback target |
| `nomsi` | never program MSI/MSI-X; drivers fall back to polling |
| `noapic` | do not program the I/O APIC; the local APIC timer still runs |
| `nox2apic` | use memory-mapped xAPIC even when CPUID advertises x2APIC |
| `mitigations=off\|auto\|on` | parsed and reserved; no CPU mitigations are implemented yet |
| `fb-log` | 2x glyphs and white-on-black for a readable phone photograph |
| `splash=on\|off\|verbose` | boot splash policy; auto is on with a framebuffer and off in qtest |
| `splash=hold` | test-image only: freeze the splash at the final step and full opacity |

## Sinks and photo mode

The console multiplexer writes to every enabled sink. `console=serial` is useful
when a screen is absent or noisy; `console=fb` leaves the screen as the only
destination, which is what a phone photo captures. `fb-log` keeps the configured
sinks but enlarges framebuffer glyphs to 2x and forces white on black. The
enlargement halves the column count, so lines are shorter; the kernel prints the
same text it always does, just larger.

`quiet` sets the logger to `Warn`; `debug` sets it to `Debug` and takes
precedence when both are present. The kernel prints the resulting level so a
test can assert it.

## Boot splash

`splash=on` draws the centred brand mark, background gradient, and progress
line even in a qtest build. `splash=off` leaves the text console visible from
the first frame. `splash=verbose` is the explicit "show me text" spelling and
behaves like `off`; it is useful when a photograph or a serial console is the
only way to see a failure. The default is `auto`: on when Limine reports a
usable framebuffer, off in `checkpoints` builds so test markers are never
delayed by the splash.

`splash=hold` is accepted only by the splash qtest kernel. It paints the final
progress step at full opacity, ignores earlier milestone animations, and prints
`QTEST: splash hold` after the frozen frame is complete. The screenshot harness
waits for that marker before it takes a dump, so a fast or slow boot cannot
change the fade stage being compared against the golden image. Product kernels
reject the option as unknown.

The framebuffer must be 32 bits per pixel, at least 640x480, and report
non-overlapping RGB masks. A missing, malformed, or too-small framebuffer is
not fatal: the kernel logs the warning and keeps the text console.

`quiet` does not disable the splash. Logger records are still written to serial
and to the kernel ring while the splash is active, so `logcat` can print them
after handoff. See [Boot walkthrough](./boot-flow.md#3a-the-boot-splash).

## APIC and MSI fallbacks

`nox2apic` is only possible because the kernel no longer asks Limine for the
`MP_FLAG_X2APIC` request flag. Limine would enable x2APIC before the kernel
runs, and on KVM clearing `IA32_APIC_BASE[10]` afterwards raises `#GP`.
With the request flag removed, firmware and Limine leave the local APIC in xAPIC
mode; `apic::init` enables x2APIC or not according to CPUID and this option, and
`apic::init_ap` brings each application processor into the same mode.

`noapic` skips I/O APIC programming and `route_isa_irq` returns `false`, so the
PS/2 keyboard is unavailable. The local APIC timer, scheduler, and storage still
work. `nomsi` makes `pci::enable_msi` return `None`; AHCI then exercises its
`PxCI` polling path and reports `irq=legacy INTx`.

## hwinfo

`hwinfo` reads one `Info` query (`INFO_HWINFO`) that the kernel renders from live
state: CPU identity/features, TSC, APIC mode, memory statistics, the ACPI
snapshot, every PCI function with the driver bound to it, block devices, USB
counts, and input counters. The kernel also renders the report during boot and
prints `QTEST: hwinfo ok bytes=...`, so a broken section is visible before
userland starts.

## Tests

`cargo xtask qtest` covers the options with per-case command lines:

- `bootopts`: `console=both nomsi noapic nox2apic mitigations=off debug`,
- `quiet`: `quiet`,
- `nox2apic`: `nox2apic` and the xAPIC marker,
- `nomsi`: an AHCI disk completed by polling (`irq=legacy INTx`),
- `console-fb`: `console=fb fb-log` with serial disabled (exit code only),
- `hwinfo`: the shell runs `/bin/hwinfo` and checks every section.
