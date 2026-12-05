# ADR-0053: CI for a runner without KVM

- Status: accepted
- Date: 2026-12-06

## Context

GitHub-hosted Ubuntu runners have no `/dev/kvm`. The pre-C1 CI assumed both KVM
and one hard-coded OVMF layout:

- `xtask` looked for `/usr/share/OVMF/OVMF_CODE.fd`, while the hosted image
  ships `/usr/share/OVMF/OVMF_CODE_4M.fd`. Forty-nine of fifty qtests died
  before booting with `no OVMF vars (OVMF_VARS.fd) found in known paths`.
- The push CI ran the full benchmark suite, which needs KVM for numbers anyone
  would compare.
- `ci-miri` ran every host-testable crate, taking 2 h 39 min.
- The Docs job pinned mdbook 0.4.40 with mdbook-mermaid 0.17.1; the preprocessor
  protocol mismatch fails with `Unable to parse the input`.
- `cargo deny` reported `pin-project-lite 0.2.18` as yanked.

## Decision

1. **Discovery, not paths.** `xtask` reads QEMU firmware descriptors from the
   user config, `/etc/qemu/firmware`, and `/usr/share/qemu/firmware`, choosing
   an `x86_64` `uefi` descriptor with a `pc-q35-*` machine, a writable NVRAM
   template, and without `secure-boot`/`enrolled-keys`. If no descriptor is
   usable it probes same-family filename pairs. `CENTAUR_OVMF_CODE` and
   `CENTAUR_OVMF_VARS` override both. `xtask doctor` prints the chosen pair and
   every rejected candidate.
2. **A tiered CI.** Push CI runs `check`, a curated TCG `qtest-core`
   (`tests/ci-core.txt`, per-case timeouts), `docs`, `supply-chain`, and
   `miri-fast`. The full TCG qtest sweep, full Miri, external link checks, and
   fuzz smoke run on schedules or manually. The hosted Ubuntu 24.04 image ships
   QEMU 8.2, where virtio-blk MSI-X requests and slirp TCP are unreliable under
   TCG; those cases stay in the nightly full sweep instead of making every pull
   request red. The push list still covers boot, panic/shutdown, thread return,
   lockdep, CPU features, boot options, in-kernel TCP, product boot, and SMP.
3. **Benchmarks are local.** Push CI runs `ci-bench-schema`, which compares the
   JSON and Markdown generators against checked-in fixtures. Timing numbers
   need KVM and a quiet host.
4. **Miri budgets.** A shared `crates/test-config.rs`, included with `#[path]`,
   cuts property cases, collection sizes, and explicit loop counts under
   `cfg(miri)`. `miri-fast` covers the unsafe-bearing crates in 15 minutes;
   `miri-full` keeps the long budgets for the weekly schedule.
5. **Container parity.** `ci/Dockerfile` reproduces Ubuntu 24.04 with the same
   apt packages and pinned Limine. `xtask ci-container <job>` runs a CI job in a
   named target volume and deliberately does not pass `/dev/kvm`.
6. **Supply chain.** The lockfile is updated past the yanked release, every
   workspace crate is `publish = false`, path wildcards are exempt while
   registry wildcards are denied, and Dependabot owns action SHA bumps.

## Consequences

- CI no longer depends on one distribution's OVMF filename. A new distro
  layout usually works through its descriptor; `doctor` explains a rejection.
- Push CI is bounded by TCG, not KVM. A full boot sweep is still covered every
  night, so a TCG-only bug cannot hide for a week.
- `miri-fast` trades property coverage for latency; the weekly `miri-full` run
  is the coverage backstop.
- `ci-container` is the faithful reproduction of a hosted runner, but it is
  slower than a native run because QEMU runs under TCG.
- The reproduction immediately paid for itself: the frame-allocator self-test
  caught `alloc_contiguous` returning an unaligned run when frame 0 was not
  free, the kernel rustdoc build caught two broken links, and `typos` was
  scanning a binary PPM fixture. Those are fixed here.
