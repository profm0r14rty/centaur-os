# Quickstart

There are two ways to run CentaurOS: boot a release ISO, or build it from
source. Both use QEMU. A disk is not required; the ISO contains the kernel,
the bootloader, and an initramfs with PID 1, the shell, and the core utilities.

## Boot the release ISO

Download `centaur-os-vX.Y.Z-x86_64.iso` from the
[releases page](https://github.com/profm0r14rty/centaur-os/releases/latest),
then run:

```sh
qemu-system-x86_64 \
  -M q35 -m 512M \
  -cdrom centaur-os-v0.1.0-x86_64.iso \
  -boot d -serial stdio
```

QEMU's default firmware is SeaBIOS on most distributions. For UEFI, add the
OVMF firmware files:

```sh
qemu-system-x86_64 \
  -M q35 -m 512M \
  -cdrom centaur-os-v0.1.0-x86_64.iso \
  -boot d -serial stdio \
  -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE.fd \
  -drive if=pflash,format=raw,file=/tmp/OVMF_VARS.fd
```

The serial console shows the kernel banner and then PID 1's welcome banner:

```text
CentaurOS 0.1.0 (Chiron) x86_64
build <git-short-hash> <date>
type help for a list of commands
centaur>
```

Product images contain no test markers or `isa-debug-exit` writes. PID 1 reads
`/etc/boot.toml`, starts the log service and configured services, and restarts
the shell if it exits. `shutdown` and `reboot` work from the shell.

> `cargo xtask iso` builds the **product** image. Use `cargo xtask iso --test`
> for the development image with the kernel and PID-1 self-test driver.
> Ordinary `cargo xtask qtest` cases build test images; `product-boot` and
> `product-persist` build and drive the product ISO.

## Build from source

Prerequisites:

- a pinned Rust nightly (installed automatically from `rust-toolchain.toml`);
- `qemu-system-x86`, OVMF, `xorriso`, `mtools`, and Limine 12.11.1;
- `git`, `make`, and a C toolchain for Limine's `bios-install` step.

On Debian/Ubuntu:

```sh
sudo apt-get install qemu-system-x86 ovmf xorriso mtools build-essential
```

Install Limine either from your distribution or from the pinned release:

```sh
curl -sSL \
  https://github.com/limine-bootloader/limine/releases/download/v12.11.1/limine-binary.tar.xz \
  -o limine-binary.tar.xz
echo "493312624a0a7a3afadcf8e9993f5418a87258d6b54f9d7ebb914037fe089220  limine-binary.tar.xz" \
  | sha256sum -c -
tar -xf limine-binary.tar.xz
make -C limine-binary
export LIMINE_DIR="$PWD/limine-binary"
export PATH="$LIMINE_DIR:$PATH"
```

Then:

```sh
git clone https://github.com/profm0r14rty/centaur-os.git
cd centaur-os
cargo xtask check     # format, clippy, host tests, kernel build
cargo xtask run       # build the product ISO and boot it under QEMU (UEFI)
cargo xtask run --bios  # legacy BIOS instead
cargo xtask iso --test  # development/test image with the self-test driver
```

`cargo xtask run` keeps the serial console on stdio, opens a GTK/SDL window,
uses 4 vCPUs and 1 GiB, attaches user networking with `8080->80` and
`2222->2222`, and reuses `target/centaur-root.img` as a persistent disk. Add
`--headless` for serial-only, `--no-disk` for the initramfs product image,
`--disk PATH` for another image, `--test-image` for the legacy test image,
`--gdb` to wait for a debugger, or `--accel tcg` to force software emulation.
Without `--accel`, xtask uses KVM when `/dev/kvm` is usable and prints the
choice. `--cpu host` pins KVM to the host CPU model.

```sh
cargo xtask run --headless --no-kvm --smp 4
cargo xtask run --disk qa.img
cargo xtask qtest --matrix          # TCG qemu64/max and KVM host, -smp 1 and 4
```

See [Booting CentaurOS](./booting.md) for the exact QEMU command lines,
keyboard capture, networking, disk reset, and troubleshooting.

## Write a USB stick

> **Warning:** `dd` overwrites the target device with no confirmation. Check
> the device name with `lsblk` and make absolutely sure it is the USB stick,
> not your system disk. Unmount every partition on the stick first.

```sh
sudo dd if=centaur-os-v0.1.0-x86_64.iso of=/dev/sdX bs=4M status=progress conv=fsync
```

The ISO is a hybrid image: the same file boots from CD/DVD, a USB stick, and
(where the firmware allows it) a plain disk. On real hardware, disable Secure
Boot first; the bootloader is not signed. See [Installation](./install.md) for
VirtualBox, VMware, and firmware notes.

## First commands

```text
centaur> uname
centaur> ls
centaur> cat etc/hello.txt
centaur> ps
centaur> free
centaur> uptime
centaur> centaurfetch
centaur> trace on
centaur> trace dump
```

The shell is typed: pipelines pass structured values, not just text. See
[Userland and the shell](./userland.md) for the language and the
[app tutorial](./app-tutorial.md) for writing your own utility.
