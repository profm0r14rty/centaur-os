# ADR-0049: `xtask run` defaults to a usable product VM

- Status: accepted
- Date: 2026-12-05

## Context

The old `cargo xtask run` booted a 512 MiB, single-vCPU test image with no
network, no disk, and no explicit display selection. That was adequate for a
developer checking a serial marker, but not for a person booting the product.

The product image now has a shell, a boot configuration, network tools, and a
persistent CentaurFS root. The human-facing run command should exercise that
shape by default while keeping a way to boot the old test image.

## Decision

- `run` builds the product ISO by default. `--test-image` selects the legacy
  development/test image.
- Defaults: 4 vCPUs, 1 GiB, GTK display with SDL fallback, serial on stdio, KVM
  when `/dev/kvm` is usable (printed), and QEMU user networking with
  `hostfwd tcp::8080-:80` and `tcp::2222-:2222`.
- The product default attaches `target/centaur-root.img`. It is created with the
  product `mkdisk` logic on first use and reused afterwards. `--disk PATH`
  selects another image; `--no-disk` boots the initramfs and attaches nothing.
- A test-image run has no default disk, preserving the old behaviour; `--disk`
  creates a full test userland with `/etc/interactive`.
- `--help` lists every flag.
- The QEMU display backend is probed with `-display help`: GTK wins when listed,
  otherwise SDL. If neither exists, the command tells the user to use
  `--headless`.
- The menu/monitor stays disabled by default so the serial console owns stdio.
  Keyboard capture uses QEMU's window shortcuts.

## Consequences

- A first run creates a 64 MiB disk under `target/`; subsequent runs persist
  files. Deleting that file resets the product root.
- The default VM uses more host resources than the old 512 MiB/1 vCPU run.
- Hosts with usable `/dev/kvm` but broken secondary-CPU bring-up need
  `--no-kvm`; the accelerator is always printed so this is diagnosable.
- The run command depends on OVMF by default. `--bios` avoids it.
- The exact QEMU command line is documented in the Booting CentaurOS chapter so
  users can reproduce or modify it without xtask.
