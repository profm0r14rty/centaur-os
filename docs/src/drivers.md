# Driver model

Phase 6 turns Chiron from a machine that only knows the CPU, memory, and timer
into one that discovers and drives real devices. The guiding rule is the same as
elsewhere: **interpret hardware in host-testable crates, keep the kernel glue
small, and make every boundary explicit**.

The layers are:

```text
userland
  │  input_read syscall (capability handle)
  ▼
kernel input capability ── PS/2 controller ── 8042 / IRQ1
  │
  ├── block registry ── virtio-blk ── modern virtio-pci ── split virtqueue
  │                  ├─ nvme       ── NVMe queues      ── PRP lists
  │                  └─ ahci       ── AHCI HBA/ports   ── command list + PRDT
  └── input ─────────── xhci       ── USB HID boot     ── interrupt IN reports
  │
  └── PCI bus ── ECAM (MCFG) or legacy 0xCF8/0xCFC
                 │
                 └── MSI / MSI-X ── local APIC ── IDT vectors 0x50..0x5f
```

Decoding, request layout, and matching live in `crates/centaur-*`; the kernel
owns MMIO, DMA allocation, and interrupt delivery.

## PCI and PCIe discovery

### Configuration space

A PCI function is addressed by segment, bus, device, and function. Two access
mechanisms exist:

- **ECAM** (PCI Express): the ACPI MCFG table names a physical window, one
  1 MiB page per bus. The kernel maps each bus lazily through `mmio::ioremap`
  with the uncached device memory type and a guard page on each side, so a
  256-bus QEMU window costs only the buses that exist. The mapping lives in the
  ECAM entry for the lifetime of the kernel.
- **Legacy**: the `0xCF8` address port and `0xCFC` data port, selected by a
  32-bit address with bit 31 set. This is the fallback when no MCFG exists.

Both paths feed the same `centaur_pci::ConfigSpace` byte view. The crate parses
vendor/device ids, class codes, header layouts, BARs, capabilities, MSI, and
MSI-X, and is tested with recorded configuration-space dumps.

### Enumeration

`pci::init` walks bus 0 and, for every function that answers (`vendor !=
0xFFFF`), records:

- identification and class,
- the header kind (endpoint, bridge, CardBus),
- sized BARs,
- the MSI/MSI-X capability offsets,
- the legacy interrupt line.

A multi-function device is detected from bit 7 of the header-type byte and all
eight functions are probed. A PCI-to-PCI bridge (`header_type & 0x7F == 1`)
supplies secondary and subordinate bus numbers; enumeration recurses into that
range with a visited set and a depth bound, so a malformed bridge cannot loop.

### BAR sizing

Memory and I/O decode is disabled while sizing:

```text
save original BAR value(s)
write 0xFFFF_FFFF (both halves for a 64-bit BAR)
read back the writable mask
restore the original value(s)
size = ~mask + 1        (with the low 4 bits or 3 bits masked)
```

A 64-bit memory BAR consumes two slots. The high half is written and read with
the low half; it is never probed independently. The decoded BAR records whether
it is I/O, 32-bit memory, or 64-bit memory, whether it is prefetchable, its
base, and its size. A zero or reserved-encoding BAR is ignored.

After sizing, the command register is rewritten with:

- memory decode if any memory BAR exists,
- I/O decode if any I/O BAR exists,
- **bus mastering** for every function.

Bus mastering is enabled explicitly and counted in the boot self-test.

### Capability lists

The capability list is walked with four guards: the status-register present
bit, a 256-byte bound, a 48-hop limit, and a visited-offset bitmap. Offsets are
*not* required to increase. QEMU's virtio devices commonly link the MSI-X
capability first and the vendor capabilities below it, so an iterator that only
follows increasing pointers silently loses the modern transport. A cycle ends
the walk instead of looping.

## Interrupts: MSI and MSI-X

Message-signalled interrupts deliver a vector directly to the local APIC. The
MSI address encodes the destination APIC id and the data is the vector:

```text
address = 0xFEE0_0000 | (lapic_id & 0xFF) << 12
data    = vector
```

- **MSI-X** is preferred. The capability names the table's BAR and offset; the
  kernel maps the table uncached (with guard pages), programs `address`, `data`,
  and an unmasked vector-control word for every entry, then drops the mapping
  before returning. The function mask is cleared and the enable bit set last.
- **MSI** writes the address and data into the capability and sets its enable
  bit. Both 32-bit and 64-bit address forms are handled.
- **Legacy INTx** is reported as `MsiKind::Legacy`. Block drivers then poll
  their completion queues with a timeout instead of relying on an I/O APIC pin
  that firmware did not describe.

Vectors `0x50..=0x5F` are handed out from a small allocator. A handler is
registered before the capability is enabled. The common trap dispatcher routes
those vectors to `pci::dispatch_vector` and sends EOI to the local APIC.

The keyboard uses ISA IRQ1, routed through the I/O APIC to vector `0x21`. The
I/O APIC redirection table starts at register `0x10`; the router preserves the
polarity/trigger bits programmed at boot, changes the vector, and clears the
mask bit.

## Driver registry

`centaur_pci::DriverRegistry` stores drivers in registration order. A driver
declares a `DeviceMatch` (vendor, device, class, sub-class, programming
interface) and an `attach` callback:

```rust
pub trait Driver: Send + Sync {
    fn name(&self) -> &'static str;
    fn device_match(&self) -> DeviceMatch;
    fn attach(&self, device: &DeviceInfo) -> bool;
}
```

The most specific rules register first. A failed `attach` is logged and does
not stop enumeration. The host tests cover precedence, wildcards, class rules,
and failed probes.

## Input

The 8042 controller is programmed directly:

1. disable the keyboard and auxiliary ports,
2. flush the output buffer,
3. read/modify/write the configuration byte: keyboard interrupt on,
   translation off, keyboard clock enabled,
4. run the controller self-test and require `0x55`,
5. enable the keyboard, select scancode set 2, and enable scanning (each
   command is acknowledged with `0xFA`).

`centaur-input` decodes set-2 make/break codes, `E0` extended keys, the `E1`
pause sequence, and controller replies. It tracks modifiers and lock keys, maps
a US layout, and implements tick-driven typematic repeat. The PS/2 mouse
three-byte packet decoder is implemented and tested, but the mouse port stays
disabled in Phase 6.

Decoded events go into a fixed 64-entry queue. When the queue is full it drops
the oldest event and counts the loss, so an interrupt can never block or
allocate. The queue is wrapped in an `InputDevice` kernel object; PID 1 receives
an `Input` capability handle and reads events with the `input_read` syscall.
`InputEvent` is a 24-byte `repr(C)` structure: kind, key/button code, x/y
deltas, flags, and a reserved word.

## virtio

### Transport

A modern virtio PCI function exposes vendor-specific capabilities for:

| Type | Region |
| --- | --- |
| 1 | common configuration |
| 2 | notification |
| 3 | ISR status |
| 4 | device-specific configuration |

`centaur_virtio` and `kernel/src/virtio.rs` discover the capabilities, map each
BAR region, and expose typed register access. Device features are read as two
32-bit words; the driver intersects them with its wanted set and **refuses to
continue unless `VIRTIO_F_VERSION_1` is offered**. It then sets `FEATURES_OK`
and verifies that the device kept the bit.

### Split virtqueue

A split queue has three DMA rings:

```text
descriptor table : 16 bytes * queue_size
available ring   : 2 (flags) + 2 (idx) + 2 * queue_size (+ event)
used ring        : 2 (flags) + 2 (idx) + 8 * queue_size (+ event)
```

Descriptors live on a free list linked through their `next` field. A request
publication is ordered:

1. write the command and any data/PRP buffers,
2. fill the descriptor chain,
3. write the head index into the available ring,
4. release fence,
5. ring the notify doorbell.

The used ring is read only after an acquire fence. Queue indices wrap modulo
the queue size; doorbells always carry the wrapped index, never a monotonically
growing counter.

### virtio-blk

Each request is a three-descriptor chain:

```text
[ request header (16 B, read) ] -> [ data (write: read-only; read: writable) ]
                                -> [ status (1 B, writable) ]
```

Flush omits the data descriptor. The driver allocates physically contiguous
`DmaBuffer`s, programs the queue in the common configuration region, and uses
MSI-X vector 0 for queue completions. The ISR acknowledges the ISR-status byte,
sets a completion flag, and wakes the waiting thread; the thread consumes the
used-ring element and checks the status byte. A bounded timeout falls back to
polling so a lost message interrupt cannot hang boot.

The driver implements `centaur_block::BlockDevice`, so Phase 7 can treat it as
storage without knowing virtio exists.

## NVMe

Initialisation is:

1. map BAR0 and decode `CAP` (queue depth, doorbell stride, page-size limits),
2. disable the controller and wait for `CSTS.RDY == 0`,
3. create 64-entry admin submission/completion queues in contiguous DMA pages,
4. program `AQA`, `ASQ`, `ACQ`, and `CC` (`IOSQES = 6`, `IOCQES = 4`), then wait
   for `RDY`,
5. `Identify` the controller and namespace (MDTS, namespace size, LBA format),
6. create one I/O completion queue and one submission queue, passing each
   queue's physical address in the create command's PRP1,
7. enable MSI-X and use vector 0 for I/O completions.

Admin commands are polled while MSI-X is still disabled. I/O commands wait on a
wait queue that the MSI-X handler wakes; the waiter then consumes the
completion entry, checks the phase tag against the expected parity, advances
the completion head, and rings the doorbell with the wrapped index.

### PRP rules

NVMe scatter/gather is expressed with Physical Region Pages. The rules are
subtle and are covered by host tests:

- transfer fits in the first page: only PRP1,
- transfer spans exactly two pages: PRP1 and PRP2 is the **second page**,
- transfer spans three or more pages: PRP2 points to a **PRP list** whose
  entries are the pages after the first.

The driver exercises both the two-page and PRP-list paths in its self-test.

## AHCI / SATA

An AHCI function is matched by class `0x01`, subclass `0x06`, programming
interface `0x01`, so ICH9 and third-party HBAs bind without a vendor table. The
driver maps BAR5 (ABAR) with the guarded MMIO allocator and resets the HBA
through `GHC.HR`, leaving `GHC.AE` set.

Port enumeration reads `PxSSTS`: a port is a candidate when detection is `3`
and power management is `1`. The signature is **not** read yet: `PxSIG` is
undefined until the FIS receive engine has seen the device's first D2H FIS.
The driver therefore allocates the command list (32 headers), FIS receive area
(256 bytes), command table (128 bytes + PRDT), and a 32 KiB bounce buffer, sets
`PxCLB`/`PxFB`, enables `FRE` and then `ST`, and waits for `PxIS.DHRS` or a
non-`0xFFFFFFFF` signature. A port whose signature is not ATA (for example the
q35 CD-ROM on ATAPI) is stopped and skipped, so an empty built-in controller
does not stop a second controller with a disk from binding.

Commands use slot 0 only:

1. clear `PxIS`,
2. zero the 32-byte header and the command table,
3. write a 20-byte H2D register FIS (`IDENTIFY DEVICE`, `READ DMA EXT`,
   `WRITE DMA EXT`, or `FLUSH CACHE EXT`),
4. build a PRDT over the bounce buffer in 4 KiB segments (one entry for
   IDENTIFY, up to eight for a 32 KiB transfer) with the interrupt bit on the
   last entry,
5. write the header (`CFL = 5`, `W` for writes, PRDT length, table address),
6. set `PxCI` bit 0 and poll it with a 2 s deadline.

`PxCI` polling is the fallback; when MSI is available the handler clears
`PxIS` and wakes the waiter, so completion is observed immediately. NCQ is not
used: one command in flight keeps the port state machine and the error paths
simple. The structures and IDENTIFY decoding live in `centaur-ahci` with host
tests, including the PRDT `bytes - 1` encoding.

The `BlockDevice` implementation exposes 512-byte sectors and is selected with
`root=ahci` (alias `sata`). The qtest case attaches a disk to an explicit
`-device ich9-ahci` controller; `cfs-ahci` formats a CentaurFS image on that
disk and boots with `root=ahci`.

## xHCI and USB HID

The xHCI function is matched by class `0x0C`, subclass `0x03`, programming
interface `0x30`. The driver maps BAR0, stops the controller, performs `HCRST`,
programs `CONFIG.MaxSlotsEn`, the DCBAA pointer, the command ring (`CRCR.RCS`),
and the event ring segment table before starting `USBCMD.RS`.

The command ring and every endpoint ring are producer rings with a Link TRB in
the last slot; the event ring is consumed by cycle bit. TRB encoding, event
decoding, descriptor walking, and HID report decoding live in `centaur-usb`
with host tests. Contexts are 32 or 64 bytes depending on `HCCPARAMS1.CSZ`, and
the DCBAA is indexed by slot id (slot 0 unused).

Root-port enumeration is:

1. read `PORTSC`; skip disconnected ports and power the port if needed,
2. write `PR`, wait for `PRC`, clear the change bits,
3. `Enable Slot`, store the device-context physical address in the DCBAA,
4. `Address Device` with a slot context (speed, root port, context entries 1)
   and an EP0 context (control, 64-byte packet, ring dequeue with DCS),
5. read the device descriptor, then the configuration descriptor,
6. `SET_CONFIGURATION(1)`, then HID `SET_PROTOCOL(boot)` and `SET_IDLE(0)`,
7. `Configure Endpoint` with an interrupt IN endpoint, then queue the first
   normal TRB on that endpoint.

Control transfers use a Setup Stage TRB with `IDT`, one Data Stage TRB with
`IOC`, and a Status Stage. The transfer event reports the **residual** length,
so the driver computes `requested - residual` before parsing the descriptor.
The same rule applies to every interrupt IN report: an 8-byte request whose
event says `0` transferred all eight bytes, not none.

Completions are polled from the timer tick and from the synchronous wait loops;
no MSI/MSI-X is enabled. A keyboard or mouse report is decoded by
`centaur-usb` and injected into the shared `InputDevice` queue, so userland sees
USB and PS/2 events through one capability. The qtest boot disables the 8042 so
the injected keys can only have come from USB.

Hubs are enumerated one level deep: the hub descriptor gives the port count, the
driver powers and resets each connected port, and addresses the downstream
device with a route string and parent hub/port fields in its slot context. A
nested hub is logged and skipped.

## Block devices

`centaur-block` defines the synchronous, object-safe interface:

```rust
pub trait BlockDevice: Send + Sync {
    fn block_size(&self) -> usize;
    fn block_count(&self) -> u64;
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError>;
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError>;
    fn flush(&self) -> Result<(), BlockError> { Ok(()) }
}
```

`checked_range` rejects misaligned lengths and out-of-range LBAs before any
hardware is touched. virtio-blk, NVMe, and AHCI all implement the trait; the
kernel's block registry is the single place the file system consults. The
command-line names are `virtio`, `nvme`, and `ahci` (`sata`), with `disk` as
the virtio-blk alias.

## RTC and power

The CMOS clock is read while `UIP` is clear and two identical samples are
required. `centaur_time::rtc` decodes BCD/binary and 12/24-hour fields, uses the
FADT century register when present, and validates the calendar. The kernel
exposes `time::wall_clock()`.

Shutdown writes `SLP_TYP | SLP_EN` to the FADT PM1a/PM1b control blocks. The
preferred values come from the DSDT `_S5` package found by the minimal scanner;
a missing package falls back to the conventional type 5 and then to QEMU's 0.
A successful write powers off before the next candidate executes. Reset uses
the FADT reset register, then the 8042 reset pulse, then a triple fault.

## Testing

- `cargo xtask check` runs 240 host tests, including fixtures for configuration
  space, BAR masks, capability chains (including backwards links), scancode
  streams, queues, virtio rings, PRP plans, and RTC decoding.
- `cargo xtask qtest` boots the ISO under QEMU q35 and verifies:
  - the lspci table and the six default q35 functions,
  - a stable RTC reading,
  - keys injected with the QEMU monitor `sendkey` command,
  - 1000 random sectors written, read back, and verified on virtio-blk,
  - interrupt-driven NVMe I/O including PRP lists,
  - an AHCI disk on an explicit `-device ich9-ahci`: IDENTIFY, a multi-entry
    PRDT transfer, and 1000 random sectors,
  - the same AHCI workload with MSI compiled out (`ahci-poll`), forcing the
    `PxCI` polling fallback,
  - a CentaurFS image mounted with `root=ahci`,
  - xHCI enumeration of a keyboard and mouse, with keys and relative motion
    injected through the QEMU monitor (`usb-input`),
  - a keyboard behind one level of USB hub (`usb-hub`),
  - an ACPI shutdown that exits QEMU with status 0.
