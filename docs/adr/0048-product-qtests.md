# ADR-0048: Product qtests drive the real product image, without test markers

- Status: accepted
- Date: 2026-12-05

## Context

The ordinary qtests boot the test image and assert on `QTEST:` markers and
`isa-debug-exit` codes. Those mechanisms must not exist in a product image, so
they cannot prove that the product boots to a usable shell or that a CentaurFS
root persists a file across a shutdown.

The harness also needs a real boot-time measurement that does not depend on
guest clocks or markers.

## Decision

- Add `product-boot` and `product-persist` to the qtest case registry.
- Both cases build the product ISO (`cargo xtask iso`) rather than the test ISO.
  An explicit `qtest --iso` is used as supplied.
- The harness runs QEMU with serial on a pipe, records the host timestamp when
  the first fixed `centaur> ` prompt arrives, and prints
  `time_to_prompt_ms`. The measurement is host-side only.
- Commands are injected through the QEMU monitor with `sendkey`. Each command
  waits for the next prompt and optionally checks a substring in the new serial
  output.
- `product-boot` runs `uname`, `ls`, `hwinfo`, and `echo hi | wc`, then
  `shutdown`, and requires ACPI power-off exit 0.
- `product-persist` builds a product CentaurFS disk with `mkdisk --product`,
  boots it, writes `persist.txt`, shuts down, boots the same disk again, reads
  the file, and shuts down again.
- By default both cases run on KVM and TCG. An explicit `--accel` restricts the
  run to that accelerator.
- Product binaries gain no test marker, hook, or debug-exit path. The product
  profile and `product-check` remain the compile-time guard.

## Consequences

- Product boot and persistence are tested with the same binaries that ship.
- The ordinary qtest cases still use the test image; the product cases are the
  only exception to the “qtest builds test images” rule.
- Time-to-prompt is comparable only within one host, accelerator, CPU model, and
  SMP configuration. It is printed as evidence, not used as a hard threshold.
- The product cases add two boots per accelerator for `product-boot`, and four
  boots per accelerator for `product-persist`.
- Command injection is best-effort keyboard input. The harness waits for the
  next prompt and checks output; it does not claim a terminal emulator.
