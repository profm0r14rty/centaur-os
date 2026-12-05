# Build from source

CentaurOS is a normal cargo workspace with one unusual requirement: the kernel
targets a custom JSON target specification and builds `core`, `alloc`, and
`compiler_builtins` from source with `-Zbuild-std`.

## Prerequisites

| Tool | Why |
| --- | --- |
| Rust nightly | pinned by `rust-toolchain.toml`; `rust-src`, `llvm-tools-preview`, `clippy`, `rustfmt` |
| `qemu-system-x86_64` | run and test the image |
| OVMF | UEFI firmware for QEMU (`ovmf`/`edk2-ovmf` package) |
| `xorriso` | build the hybrid ISO |
| `mtools` | ISO/EFI image handling |
| Limine 12.11.1 | bootloader binaries and `limine bios-install` |
| `git`, `make`, C toolchain | fetching/building Limine if you use the release tarball |

`LIMINE_DIR` selects the directory containing `limine-bios.sys`,
`limine-bios-cd.bin`, `limine-uefi-cd.bin`, `BOOTX64.EFI`, and the `limine`
tool. It defaults to `/usr/share/limine`.

`cargo xtask doctor` prints the QEMU version, accelerators, chosen OVMF pair,
every rejected firmware candidate, the ISO/mtools/Limine versions, `/dev/kvm`
state, and free disk. It exits non-zero when a tool required by `--job` is
missing. Firmware discovery reads QEMU's `*.json` descriptors first and falls
back to same-size filename pairs; `CENTAUR_OVMF_CODE` and `CENTAUR_OVMF_VARS`
override both (ADR-0053).

## Commands

```sh
cargo xtask build              # debug kernel ELF
cargo xtask build --release    # release kernel ELF
cargo xtask iso                # PRODUCT image (no test features by default)
cargo xtask iso --test         # development/test image (self-tests + markers)
cargo xtask iso --features qtest-panic   # --features implies --test
cargo xtask run                # build the product ISO and boot under QEMU
cargo xtask run --bios --headless --no-kvm
cargo xtask check              # the local gate, including product-check
cargo xtask product-check      # prove the product binaries contain no tests
cargo xtask qtest              # boot/test matrix (product cases use the product ISO)
```

`iso` builds the product image by default. It enables no kernel or userland
test feature and ships only the product utility set. `iso --test` builds the
legacy development image used by the qtests, with `selftest`, `checkpoints`,
`/etc/interactive`, `/etc/poweroff`, and the test utilities. Ordinary `qtest`
cases build a test image, even when `--iso` is not supplied; `product-boot` and
`product-persist` build the product ISO. `release` and `run` build product
images.

The kernel is built with the `x86_64-centaur-kernel` target and linked by
`kernel/linker.ld` as a static PIE at `0xffffffff80000000`. Userland is built
for `x86_64-centaur-user` and embedded in the CentaurFS/initramfs image.

## What `cargo xtask check` runs

1. `cargo fmt --all -- --check`
2. clippy on the host workspace and on the kernel target with `-D warnings`
3. host unit, property, and loom tests
4. a release kernel build
5. `product-check`: isolated debug and release product builds, a byte/symbol
   scan for test markers, and a `cargo tree -e features` check
6. the `unsafe` inventory audit

The gate intentionally does not run QEMU; `cargo xtask qtest` does that. See
[Testing and the gates](./testing.md).

## Target layout

| Path | Purpose |
| --- | --- |
| `targets/x86_64-centaur-kernel.json` | freestanding, soft-float, no red zone, kernel code model |
| `targets/x86_64-centaur-user.json` | userspace, static PIE, same ABI |
| `kernel/linker.ld` | higher-half layout, `.requests*`, `.hoofprint`, NX stacks |
| `boot/limine.conf` | Limine entries, KASLR, module paths, command line |
| `.cargo/config.toml` | the `cargo xtask` alias |

## Troubleshooting

- **`limine: command not found`** — put `$LIMINE_DIR` on `PATH` or set
  `LIMINE_DIR` to the build directory.
- **No OVMF** — install `ovmf` (Debian/Ubuntu) or `edk2-ovmf` (Fedora); or use
  `cargo xtask run --bios`. `cargo xtask doctor` lists every firmware candidate
  it rejected and why.
- **KVM does not boot** — the bench and test tools fall back to TCG. Force it
  with `--no-kvm`; timing numbers are only comparable within one accelerator.
- **The ISO is stale** — `cargo xtask iso` removes and recreates `iso_root/`
  and writes `centaur.iso`.
