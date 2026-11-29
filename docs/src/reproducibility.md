# Reproducible builds

CentaurOS aims for **bit-identical** release ISOs from the same source tree,
toolchain, and environment. The current build is reproducible for the kernel
and userland binaries; the ISO has a small number of documented limits.

## Pinned inputs

| Input | Pin |
| --- | --- |
| Rust | `nightly-2026-11-26` in `rust-toolchain.toml` |
| Limine | v12.11.1, tarball SHA-256 `493312624a0a7a3afadcf8e9993f5418a87258d6b54f9d7ebb914037fe089220` |
| Kernel target | `targets/x86_64-centaur-kernel.json` |
| User target | `targets/x86_64-centaur-user.json` |
| Cargo lockfile | committed `Cargo.lock` |
| QEMU | not part of the artifact; only used for tests |

CI installs the same toolchain and Limine release. The Limine tarball checksum
is verified before use.

## Timestamps

`xtask iso` sets `SOURCE_DATE_EPOCH` for xorriso. The value is, in order:

1. the `SOURCE_DATE_EPOCH` environment variable, if set;
2. the commit timestamp of `HEAD` (`git show -s --format=%ct`);
3. a fixed fallback (`1700000000`) when git is unavailable.

`xtask iso` sets every staged file and directory timestamp to that epoch
before xorriso runs (xorriso does not apply `SOURCE_DATE_EPOCH` to Rock Ridge
directory records itself). `-R -r` normalises permissions and ownership.
`limine bios-install` patches the El Torito boot image deterministically for a
given input ISO.

## Building reproducibly

```sh
export SOURCE_DATE_EPOCH=$(git show -s --format=%ct HEAD)
cargo xtask release 0.1.0 --no-clean --skip-qtest
sha256sum dist/centaur-os-v0.1.0-x86_64.iso
```

Build twice and compare the hashes. On the reference host, two consecutive
`cargo xtask iso --output /tmp/a.iso` and `... /tmp/b.iso` runs produced the
same SHA-256. The `--no-clean` flag reuses artifacts; the release
workflow always starts from a clean runner, which is the canonical
environment.

## Known limits

- **Absolute paths.** Rust embeds source paths in some debug information. The
  release profile uses `debug = "line-tables-only"` for the kernel and strips
  userland, which keeps this small but not formally zero.
- **Build directory.** A different workspace path can change embedded paths and
  therefore binary hashes. Use the same path (CI uses `/home/runner/work/...`)
  when comparing.
- **Host tool versions.** xorriso and `limine` must be the same versions; the
  ISO layout and the BIOS install patch are tool-dependent.
- **CPU and accelerator.** The artifact does not depend on the host CPU, but the
  benchmark numbers do. Never mix KVM and TCG results.
- **Timestamp granularity.** xorriso records whole seconds; `SOURCE_DATE_EPOCH`
  has the same granularity.
- **Firmware.** OVMF is not part of the ISO. The image is bootable, but the
  firmware version affects runtime behaviour, not the artifact hash.

## Verifying a release

```sh
sha256sum -c SHA256SUMS
```

The release notes record the source commit, the toolchain, the Limine version,
and the `SOURCE_DATE_EPOCH` used, so a third party can attempt a rebuild and
compare.
