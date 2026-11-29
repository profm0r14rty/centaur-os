# Release process

Releases are built from a clean tree, tested as an ISO, and published with
checksums and notes extracted from `CHANGELOG.md`. The same steps run locally
and in `.github/workflows/release.yml`.

## Versioning

CentaurOS uses semantic versioning for the user-visible release and a separate
ABI version for the kernel/user boundary:

- `[workspace.package] version` in `Cargo.toml` is the release version;
- `ABI_VERSION` in `crates/centaur-abi` is bumped whenever a syscall number,
  struct layout, or ABI rule changes;
- `CHANGELOG.md` has a `## [X.Y.Z] - YYYY-MM-DD` section for every release.

## Local release

```sh
cargo xtask release 0.1.0
```

The command:

1. validates the version string;
2. optionally runs `cargo clean` (skip with `--no-clean`, or use `--dry-run`
   to reuse the current build);
3. builds the kernel and userland in release mode and creates a hybrid ISO;
4. writes `dist/centaur-os-v0.1.0-x86_64.iso`;
5. writes `dist/SHA256SUMS` and `dist/RELEASE_NOTES.md`;
6. optionally boots the artifact with `qtest` (disable with `--skip-qtest`).

A dry run still produces the ISO and checksums, but does not delete `target/`:

```sh
cargo xtask release 0.1.0 --dry-run --skip-qtest
```

## Tag workflow

`.github/workflows/release.yml` runs on a `v*` tag:

1. check out the tag;
2. install the pinned Rust toolchain, QEMU, OVMF, xorriso, mtools, and Limine;
3. run `cargo xtask release "${GITHUB_REF_NAME#v}" --no-clean`;
4. boot the produced ISO with `cargo xtask qtest --case normal --iso <file>`;
5. create a GitHub Release and attach the ISO, `SHA256SUMS`, and notes.

The tag and the `CHANGELOG.md` entry must agree. If the changelog section is
missing, the release job fails rather than publishing empty notes.

## Reproducibility

See [Reproducible builds](../reproducibility.md). In short: the toolchain and
Limine are pinned, `SOURCE_DATE_EPOCH` is derived from the commit timestamp,
and the ISO is built by a fixed xorriso invocation. File ownership is
normalised by `-R -r`; the Limine BIOS install step is deterministic for a
given input image.

## Checklist

- [ ] `cargo xtask check` passes.
- [ ] The relevant `qtest` cases pass, including `normal`, `shell`, and the
      security cases.
- [ ] `CHANGELOG.md` has the version section.
- [ ] `cargo xtask release X.Y.Z --dry-run` produces checksums.
- [ ] A real boot of the produced ISO reaches the shell or the test marker.
- [ ] The tag is `vX.Y.Z` and the release notes are attached.
