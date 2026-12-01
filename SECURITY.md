# Security Policy

CentaurOS is pre-release research software. It is not yet suitable for
security-sensitive deployment. This document describes how to report a
vulnerability and what to expect.

## Reporting a vulnerability

**Do not open a public issue for a security bug.**

Use GitHub's private vulnerability reporting for this repository:

1. Open the repository's **Security** tab.
2. Choose **Report a vulnerability**.
3. Include the affected component, the kernel/userland version or commit,
   a minimal reproducer (a qtest case, a fuzz input, or a boot log), and the
   impact you believe it has.

If GitHub private reporting is unavailable, contact the maintainers through the
address in the repository's commit metadata and mark the message
`[CentaurOS security]`.

Please include:

- the exact commit (`git rev-parse HEAD`) and toolchain (`rust-toolchain.toml`);
- the QEMU command line or hardware, including the CPU model;
- whether the issue is reachable from ring 3, from a malicious filesystem
  image, from a network packet, or only from the bootloader;
- any crash log, serial output, or `progress.md`-style reproduction steps.

## What to expect

| Stage | Target |
|---|---|
| Acknowledgement | 5 working days |
| Initial triage and severity | 10 working days |
| Fix or mitigation plan | 30 days for high/critical, next release for lower severity |
| Public disclosure | coordinated, normally 90 days after acknowledgement |

We will credit reporters unless they ask to remain anonymous. There is no bug
bounty.

## Supported versions

Only the latest commit on the default branch is supported. There are no
released versions and no backport branches.

## Scope

In scope:

- the Chiron kernel (`kernel/`), including syscall handling, capabilities,
  the ELF loader, the VFS/CentaurFS, networking, and the async ring;
- the host-testable crates under `crates/`;
- the userland runtime and core utilities under `userland/`;
- the boot configuration and the `xtask` test harness where it affects the
  shipped image.

Out of scope:

- physical attacks, DMA attacks without an IOMMU, and malicious firmware;
- side channels that require co-resident execution on the same physical core
  (see ADR-0027 for the speculative-execution position);
- denial of service caused by unplugging devices or exhausting host resources;
- issues in third-party tooling (QEMU, Limine, OVMF) unless CentaurOS relies on
  the unsafe behaviour.

## Security-relevant design documents

- [`docs/security/threat-model.md`](docs/security/threat-model.md) — assets,
  attackers, trust boundaries, and STRIDE analysis per subsystem.
- [`docs/security/unsafe-inventory.md`](docs/security/unsafe-inventory.md) —
  generated inventory of every `unsafe` block.
- [`docs/adr/0027-speculative-execution.md`](docs/adr/0027-speculative-execution.md)
  — what is and is not mitigated against transient execution.

## Hardening status

KASLR is active (Limine slides the PIE kernel), stack canaries are built with
`-Z stack-protector=strong`, SMEP/SMAP/UMIP/NX and CR0.WP are enabled when the
CPU supports them, freed frames are zeroed, usercopy is range-checked and
bounded, and the CI gate runs SMEP/SMAP/NX negative tests plus fuzzing and
Miri. These are defence-in-depth measures, not a claim that the system is
secure.

The capability layer adds four enforced boundaries: a directory capability is a
subtree root (canonical paths, no parent pointer, `..` rejected at the root);
rename/link require `WRITE` on both directory capabilities; a `Net` capability
carries a `CIDR:port` and listen-port scope; and a `Spawn` capability carries a
program allowlist. `cap_revoke` invalidates a whole delegation tree, including
copies already transferred over a channel or to a child process. The spawn
allowlist is path-based, not an executable digest; see the threat model for that
residual risk.
