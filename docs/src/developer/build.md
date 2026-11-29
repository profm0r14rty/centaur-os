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

## Commands

```sh
cargo xtask build              # debug kernel ELF
cargo xtask build --release    # release kernel ELF
cargo xtask iso                # kernel + userland + hybrid ISO (release)
cargo xtask iso --features qtest-panic
cargo xtask run                # build ISO and boot under QEMU (UEFI)
cargo xtask run --bios --headless --no-kvm
cargo xtask check              # the local gate
cargo xtask qtest              # the full boot/test matrix
```

The kernel is built with the `x86_64-centaur-kernel` target and linked by
`kernel/linker.ld` as a static PIE at `0xffffffff80000000`. Userland is built
for `x86_64-centaur-user` and embedded in the CentaurFS/initramfs image.

## What `cargo xtask check` runs

1. `cargo fmt --all -- --check`
2. clippy on the host workspace and on the kernel target with `-D warnings`
3. host unit, property, and loom tests
4. a release kernel build
5. the `unsafe` inventory audit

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
  `cargo xtask run --bios`.
- **KVM does not boot** — the bench and test tools fall back to TCG. Force it
  with `--no-kvm`; timing numbers are only comparable within one accelerator.
- **The ISO is stale** — `cargo xtask iso` removes and recreates `iso_root/`
  and writes `centaur.iso`.
