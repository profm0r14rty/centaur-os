# Booting CentaurOS

`cargo xtask run` is the human-facing boot path. It builds the **product**
image, creates or reuses a persistent CentaurFS disk, and starts QEMU with a
window, serial on stdio, and user-mode networking.

```sh
cargo xtask run                 # product image, GTK/SDL window, persistent disk
cargo xtask run --no-disk       # initramfs product image, no disk
cargo xtask run --disk qa.img   # create/reuse a specific disk
cargo xtask run --test-image    # legacy development/test image
cargo xtask run --headless      # serial-only, no window
cargo xtask run --bios          # SeaBIOS instead of UEFI/OVMF
```

## Defaults

| Setting | Default |
| --- | --- |
| Image | product ISO (`cargo xtask iso`) |
| Display | GTK when QEMU lists it, otherwise SDL |
| Serial | stdio |
| Accelerator | KVM when `/dev/kvm` is usable, otherwise TCG; the choice is printed |
| vCPUs | 4 (`--smp N` overrides) |
| Memory | 1 GiB |
| Networking | QEMU user mode, `hostfwd tcp::8080-:80` and `tcp::2222-:2222` |
| Disk | `target/centaur-root.img`, created with product `mkdisk` on first use |
| Monitor | disabled; use the QEMU window shortcuts or add `-monitor` manually |

`--test-image` uses the self-test image and does not create a disk unless
`--disk PATH` is supplied. A test-image disk is built with the full test
userland and `/etc/interactive`.

`cargo xtask run --help` lists every flag.

## Equivalent QEMU command lines

The UEFI form, matching the `run` defaults:

```sh
qemu-system-x86_64 \
  -M q35 -m 1024M -smp 4 \
  -cdrom centaur.iso -boot d \
  -serial stdio -monitor none -no-reboot \
  -accel kvm -cpu host \
  -display gtk \
  -netdev user,id=net0,hostfwd=tcp::8080-:80,hostfwd=tcp::2222-:2222 \
  -device virtio-net-pci,netdev=net0 \
  -drive if=none,id=run0,format=raw,file=target/centaur-root.img \
  -device virtio-blk-pci,drive=run0 \
  -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE.fd \
  -drive if=pflash,format=raw,file=/tmp/OVMF_VARS.fd
```

Omit the two `if=pflash` drives for the SeaBIOS/BIOS path, or pass `--bios`.
Use `-display none` for a headless boot and `-display sdl` when GTK is not
available.

To boot without a disk, remove the `run0` drive and virtio-blk device. To use a
different disk, change the `file=` path.

## Keyboard capture

Click the QEMU window before typing. QEMU grabs the keyboard:

- `Ctrl-Alt-G` releases the keyboard grab.
- `Ctrl-Alt-2` switches to the QEMU monitor.
- `Ctrl-Alt-1` returns to the guest display.
- In the monitor, `sendkey ret`, `sendkey spc`, or `sendkey shift-backslash`
  inject keys without a grabbed keyboard.

The serial console is also on the terminal that launched `xtask`. The kernel
prints its banner and PID 1's welcome banner there.

## Networking

The default user-mode network forwards host TCP 8080 to guest port 80 and host
TCP 2222 to guest port 2222. The guest uses `10.0.2.15` and reaches the host at
`10.0.2.2`.

```sh
curl http://127.0.0.1:8080/        # a guest service listening on :80
nc 127.0.0.1 2222                 # a guest service listening on :2222
```

The default product boot.toml starts no network service, so these forwards are
only useful after a service such as `chttpd` is added under `[[service]]`.

## Persistent disk

The default disk is `target/centaur-root.img`. Delete it to get a fresh image on
the next run:

```sh
rm -f target/centaur-root.img
cargo xtask run
```

`--disk PATH` uses another image and creates it on first use. `--no-disk` boots
the product initramfs and leaves the disk untouched.

## Troubleshooting

- **KVM is not usable**: the command prints `xtask: accelerator: TCG` when
  `/dev/kvm` cannot be opened. Fix permissions/groups or use `--no-kvm`.
- **No OVMF**: install `ovmf`/`edk2-ovmf`, or use `--bios`.
- **GTK is unavailable**: xtask prints `xtask: display: sdl (GTK unavailable)`.
  If neither GTK nor SDL exists, use `--headless`.
- **No graphical display**: `DISPLAY`/Wayland may be unset; use `--headless`.
- **Port already in use**: stop the host service using 8080 or 2222, or edit the
  `hostfwd` arguments.
- **No prompt**: check `/etc/boot.toml` in the image and whether the disk has a
  valid product root. `--no-disk` falls back to the initramfs.
- **Guest stops after CPU 1 under KVM**: some hosts/KVM configurations cannot
  start the guest's secondary CPUs. Use `--no-kvm --smp 4` to verify the SMP
  path under TCG, and report the host/KVM details.
- **Disk permission error**: make sure the parent directory is writable or use
  `--no-disk`.
- **Limine missing**: set `LIMINE_DIR` and put the `limine` tool on `PATH`.
