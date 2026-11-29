# Boot walkthrough

This chapter follows a real boot from the firmware to the shell prompt. Source
links point at the `main` branch; line numbers may drift as the tree changes,
but the function names are stable.

## 1. Firmware and Limine

The ISO is a hybrid image. On a UEFI machine the firmware loads
`/EFI/BOOT/BOOTX64.EFI`; on a BIOS machine it runs Limine's first-stage boot
sector from `boot/limine/limine-bios-cd.bin`. Limine then parses
[`boot/limine.conf`](https://github.com/profm0r14rty/centaur-os/blob/main/boot/limine.conf),
loads the kernel ELF and the initramfs module, enters 64-bit long mode, sets up
paging and a stack, applies the KASLR slide, and jumps to the kernel entry
point.

```mermaid
sequenceDiagram
    participant FW as Firmware
    participant L as Limine
    participant K as Chiron
    participant I as init (PID 1)
    participant S as shell
    FW->>L: load boot image
    L->>L: parse limine.conf, load ELF + cpio
    L->>L: long mode, paging, HHDM, KASLR
    L->>K: jump to _start with requests filled
    K->>K: kmain: console, memory map, frames
    K->>K: build page tables, switch CR3/RSP
    K->>K: GDT/IDT, ACPI, APIC, timer, SMP
    K->>K: PCI, block, VFS mount, self-tests
    K->>I: spawn /bin/init (PID 1)
    I->>I: acquire net + trace caps, run boot suite
    I->>S: start shell service from /etc/services
    S->>S: interactive loop on the console
```

The kernel declares its Limine requests in `.requests*` sections. `KEEP()` in
`kernel/linker.ld` stops `--gc-sections` from removing them:

| Request | Purpose |
| --- | --- |
| `BaseRevision` | Verify the bootloader protocol version. |
| `Framebuffer` | Linear framebuffer for the console. |
| `Memmap` | Usable and reserved physical memory. |
| `Hhdm` | Higher-half direct-map offset. |
| `Rsdp` | ACPI root pointer. |
| `ExecutableAddress` | Kernel base for KASLR diagnostics. |
| `Modules` | The initramfs module. |
| `Smp` | The CPU list, with x2APIC requested when supported. |

## 2. `_start` to `kmain`

[`_start`](https://github.com/profm0r14rty/centaur-os/blob/main/kernel/src/main.rs#L167)
runs before the kernel has a heap, a scheduler, or its own page tables:

1. install a stack canary from the TSC (`stackprot::init_early`);
2. record the boot stack bounds for the panic tracer (`cpu::init_stack_bounds`);
3. call `kmain`.

[`kmain`](https://github.com/profm0r14rty/centaur-os/blob/main/kernel/src/main.rs#L176)
runs on Limine's stack and page tables. It:

- initialises COM1 and prints an early serial banner;
- attaches Limine's framebuffer and installs the console multiplexer and logger;
- prints the memory map and the HHDM offset;
- builds the bitmap frame allocator from the memory map and reserves low memory;
- enables NX, SMEP, SMAP, and write-protect;
- builds the kernel's own PML4, guarded stacks, and heap window
  ([`build_page_tables`](https://github.com/profm0r14rty/centaur-os/blob/main/kernel/src/main.rs#L808));
- calls `mm::paging::activate`, which writes `CR3`, switches `RSP`, and jumps to
  the continuation.

`kmain` never returns, and `activate` deliberately abandons Limine's page
tables. The continuation is mapped identically in both trees, so no access
happens through a stale mapping.

## 3. `kmain_after_switch`

[`kmain_after_switch`](https://github.com/profm0r14rty/centaur-os/blob/main/kernel/src/main.rs#L276)
now runs on the kernel's own stack, page tables, and write-combining
framebuffer. In order:

1. Verify the `CR3` switch and rebuild the framebuffer window.
2. Run the page-table self-test.
3. Load the GDT, TSS, IDT, and guarded IST stacks
   ([`gdt::init`](https://github.com/profm0r14rty/centaur-os/blob/main/kernel/src/gdt.rs#L62),
   [`idt::init`](https://github.com/profm0r14rty/centaur-os/blob/main/kernel/src/idt.rs#L60)).
4. Program `STAR`, `LSTAR`, and `SFMASK` for `SYSCALL`/`SYSRET`
   ([`syscall::init`](https://github.com/profm0r14rty/centaur-os/blob/main/kernel/src/syscall.rs#L66)).
5. Parse ACPI, bring up the local and I/O APICs, the HPET/PIT, and the periodic
   LAPIC timer.
6. Seed the CSPRNG and reseed the stack canary.
7. Run the trap, timer, stack, heap, and scheduler self-tests.
8. Release the application processors through Limine's MP request, then reclaim
   the bootloader's page tables and reclaimable memory now that every CPU uses
   the kernel's tables.
9. Initialise power, PCIe ECAM, the RTC, PS/2 input, and the virtio-blk,
   virtio-net, and NVMe drivers.
10. Bring up networking (DHCP), then mount the root: CentaurFS from the `root=`
    device, or the initramfs when no disk root is available.
11. Run the allocator stress smoke test, the user-memory self-test, the process,
    capability, syscall, channel, signal, futex, ring, and `wait_many`
    self-tests. Test-only kernel features deliberately fault here and exit QEMU.
12. Start the CentaurFS write-back thread, reset the PID counter, and spawn
    `/bin/init`.

## 4. Spawning PID 1

[`spawn_init_from_root`](https://github.com/profm0r14rty/centaur-os/blob/main/kernel/src/main.rs#L1055)
opens `bin/init` relative to the root capability, reads the whole ELF, and calls
`process::spawn_from_elf_with_caps`. The child receives exactly one capability:
the root directory handle as handle 0. There is no ambient `/`.

The initramfs path is
[`mount_initramfs`](https://github.com/profm0r14rty/centaur-os/blob/main/kernel/src/main.rs#L1030):
it finds the `initramfs.cpio` module, decodes the `newc` archive into a tmpfs,
and installs that tmpfs as the root node.

The kernel then waits for PID 1 to exit and writes the success marker:

```text
QTEST: boot ok
```

## 5. PID 1: `init`

[`user_main`](https://github.com/profm0r14rty/centaur-os/blob/main/userland/init/src/main.rs#L34)
is the userspace entry point installed by `centaurlib`'s `_start`. It:

1. calls `net_acquire` and `trace_acquire`; PID 1 is the only process allowed
   to obtain those capabilities;
2. reads `/etc/hello.txt` through the root capability and exercises persistence
   when the image contains a CentaurFS test root;
3. runs the IPC, ring, `wait_many`, heap, and async runtime self-tests;
4. applies `/etc/policy.toml` to the manifests in `/etc/manifests`;
5. starts the log service (`logd`) with one channel endpoint;
6. runs `/etc/utiltest.script` through `shell --script`, then the tracing,
   benchmark, crash-log, network, and syscall-fuzzer suites when the image
   requests them;
7. starts every entry in `/etc/services`.

A service entry such as

```text
shell /bin/shell
```

is spawned with the root capability and, when present, the log channel. The
shell service also receives the input device and a completion signal.

## 6. The shell prompt

[`shell::main`](https://github.com/profm0r14rty/centaur-os/blob/main/userland/tools/src/shell.rs#L404)
either executes a script (`--script FILE`) or drops into
[`interactive`](https://github.com/profm0r14rty/centaur-os/blob/main/userland/tools/src/shell.rs#L479).
The interactive loop reads key events from the input capability, line-edits,
parses a typed pipeline, resolves built-ins or `/bin` utilities, and renders
structured values. External utilities are spawned with capability transfers;
they do not inherit a global descriptor table.

The prompt is:

```text
centaur>
```

## Failure paths

- A missing or invalid root device falls back to the initramfs; failing both
  logs `could not mount the initramfs`.
- A user fault in ring 3 becomes `SIGSEGV` for that process, not a kernel
  panic. Kernel faults print a register dump and, for `#DF`, use the IST stack.
- A panic writes the Hoofprint flight recorder and, when a CentaurFS tail is
  available, a crash record that the next boot can read.

For the exact test matrix, see [Testing and the gates](./developer/testing.md).
