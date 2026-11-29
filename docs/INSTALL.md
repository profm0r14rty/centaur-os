# Installing CentaurOS

CentaurOS ships as a hybrid ISO. The same file boots on BIOS and UEFI, from a
CD/DVD, a USB stick, or a virtual machine. This page covers QEMU, VirtualBox,
VMware, real hardware, and writing a USB stick.

**Minimum requirements:** x86-64 CPU with NX and long mode, 512 MiB RAM,
PS/2 or emulated USB keyboard, and either a virtio-blk, virtio-net, or NVMe
device for storage/networking. A framebuffer or serial console is required for
output.

## QEMU

BIOS (SeaBIOS):

```sh
qemu-system-x86_64 \
  -M q35 -m 512M \
  -cdrom centaur-os-v0.1.0-x86_64.iso \
  -boot d -serial stdio
```

UEFI (OVMF):

```sh
cp /usr/share/OVMF/OVMF_VARS.fd /tmp/centaur-OVMF_VARS.fd
qemu-system-x86_64 \
  -M q35 -m 512M \
  -cdrom centaur-os-v0.1.0-x86_64.iso \
  -boot d -serial stdio \
  -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE.fd \
  -drive if=pflash,format=raw,file=/tmp/centaur-OVMF_VARS.fd
```

Add `-display none` for a serial-only boot, `-smp 4` for four CPUs, or
`-enable-kvm` on Linux with `/dev/kvm`. OVMF paths vary by distribution:
`/usr/share/edk2/x64/OVMF_CODE.fd` and `OVMF_CODE.4m.fd` are common
alternatives.

## VirtualBox

1. Create a VM: type **Other/Unknown (64-bit)**, 512 MiB RAM or more.
2. Attach the ISO to the optical drive.
3. Disable EFI if the VirtualBox EFI implementation fails to boot; the BIOS
   path is the tested one.
4. Enable the **PS/2** keyboard (the default) and, for networking, a
   **virtio-net** adapter if available.

Command-line equivalent:

```sh
VBoxManage createvm --name CentaurOS --ostype Other_64 --register
VBoxManage modifyvm CentaurOS --memory 512 --boot1 dvd --firmware bios
VBoxManage storagectl CentaurOS --name IDE --add ide --controller PIIX4
VBoxManage storageattach CentaurOS --storagectl IDE --port 0 --device 0 \
  --type dvddrive --medium centaur-os-v0.1.0-x86_64.iso
VBoxManage startvm CentaurOS
```

VirtualBox's default disk controller is AHCI/SATA, which CentaurOS does not
drive. Use the ISO only, or attach a virtio-blk device where the build supports
it.

## VMware

1. Create a **Other 64-bit** VM with 512 MiB RAM.
2. Point the CD/DVD drive at the ISO and enable **Connect at power on**.
3. Disable Secure Boot in the firmware settings.

With `vmrun`:

```sh
vmrun -T ws create -D centaur-os centaur-os.vmx
# Add the ISO to the VM's CD/DVD device in the GUI or vmcli, then:
vmrun -T ws start centaur-os.vmx
```

VMware's default LSI/AHCI storage is not driven by CentaurOS. Boot the ISO
without a virtual disk, or add a virtio-blk device.

## Real hardware

1. Download the ISO and verify it:

   ```sh
   sha256sum -c SHA256SUMS
   ```

2. Write it to a USB stick (see below).
3. Enter the firmware setup and **disable Secure Boot**. CentaurOS does not
   have a signed bootloader.
4. Select the USB stick in the one-time boot menu. Use UEFI if available;
   legacy/CSM works too.
5. If the machine has no serial port, use the graphical framebuffer console.

Known-good hardware is limited. Laptops with only NVMe and an Intel/Realtek
Wi-Fi card will boot but may have no network; USB keyboards work through the
PS/2-emulation path on most firmware. Report results with the exact model and
firmware version.

## Writing a USB stick

> **Warning:** this destroys all data on the target device. Confirm the device
> with `lsblk` (Linux) or `diskutil list` (macOS) before running `dd`.
> Unmount every partition on the stick first.

Linux/macOS:

```sh
sudo dd if=centaur-os-v0.1.0-x86_64.iso of=/dev/sdX bs=4M status=progress conv=fsync
sync
```

On macOS the target is `/dev/rdiskN` (raw device). On Windows, use Rufus in
**DD image mode**; do not use ISO mode, which rewrites the hybrid boot layout.

The ISO contains a protective MBR, an El Torito BIOS boot image, and an EFI
System Partition, so the same stick boots both firmware types.

## Verifying the image

Every release publishes `SHA256SUMS`:

```sh
sha256sum -c SHA256SUMS
```

To check the boot without installing anything, use QEMU as above. A successful
boot prints the kernel banner and, on the test image, `QTEST: boot ok`.

## Unsupported configurations

- Secure Boot enabled.
- 32-bit-only firmware or CPUs without long mode/NX.
- Disks attached only through AHCI/SATA in VirtualBox/VMware.
- Wi-Fi-only networking (the stack drives virtio-net only).
- Apple Silicon or other non-x86-64 hosts.
