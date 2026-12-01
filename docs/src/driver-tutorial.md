# Tutorial: write your first CentaurOS driver

This walkthrough builds a minimal PCI driver for a tiny virtual device. The
device is intentionally small: one 4 KiB memory BAR with an identification
register, a control register, and one MSI-X vector. The same skeleton is what
`virtio-blk` and `nvme` use, only with more registers and DMA.

The finished driver will:

1. match a vendor/device pair,
2. map its BAR as uncached MMIO,
3. verify a magic value,
4. enable MSI-X and handle one interrupt,
5. log what it found.

## 1. Put the decisions in a host-testable crate

Hardware-independent logic belongs in `crates/`. Create
`crates/centaur-demo/src/lib.rs`:

```rust
#![no_std]
#![forbid(unsafe_code)]

/// MMIO register offsets for the demo device.
pub const REG_IDENT: u32 = 0x00;
pub const REG_CONTROL: u32 = 0x04;
pub const REG_STATUS: u32 = 0x08;

/// The identification value the device must report.
pub const IDENT_VALUE: u32 = 0xCAFE_0001;
/// Control bit: enable the device's counter.
pub const CONTROL_ENABLE: u32 = 1 << 0;

/// A decoded register snapshot, unit-testable without hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Registers {
    pub ident: u32,
    pub control: u32,
    pub status: u32,
}

impl Registers {
    /// `true` when the identification register matches this driver.
    pub const fn matches(&self) -> bool {
        self.ident == IDENT_VALUE
    }

    /// Build the control value that enables the counter and keeps the rest.
    pub const fn enabled(&self) -> u32 {
        self.control | CONTROL_ENABLE
    }
}
```

Add a fixture test that decodes a small byte array (the same way
`centaur-pci` tests configuration space). This is the part that should never
need QEMU to reproduce a bug.

## 2. Describe the match rule

Add a small driver object in the kernel. `centaur_pci::Driver` is the contract:

```rust
use centaur_pci::{DeviceInfo, DeviceMatch, Driver};

struct DemoDriver;

static DRIVER: DemoDriver = DemoDriver;

impl Driver for DemoDriver {
    fn name(&self) -> &'static str {
        "demo"
    }

    fn device_match(&self) -> DeviceMatch {
        DeviceMatch::vendor_device(0xCAFE, 0x0001)
    }

    fn attach(&self, device: &DeviceInfo) -> bool {
        crate::demo::init(device.index)
    }
}

pub fn driver() -> &'static dyn Driver {
    &DRIVER
}
```

The registry walks every enumerated function once and calls the first matching
driver's `attach`. Returning `false` means "not mine after all" and is logged;
it does not stop enumeration.

## 3. Map the BAR

The bus code has already sized every BAR and enabled bus mastering. `attach`
turns the BAR into a virtual address:

```rust
pub fn init(index: usize) -> bool {
    let Some(device) = pci::device(index) else {
        return false;
    };
    let Some(bar) = device.bars[0].filter(centaur_pci::Bar::is_memory) else {
        warn!(target: "demo", "missing memory BAR0");
        return false;
    };
    let Some(registers) = mmio::ioremap(bar.base, bar.size, mmio::CacheType::Uncached) else {
        warn!(target: "demo", "cannot map BAR0");
        return false;
    };
    let base = registers.base();

    let ident = mmio::read32(base + u64::from(demo::REG_IDENT));
    let control = mmio::read32(base + u64::from(demo::REG_CONTROL));
    let status = mmio::read32(base + u64::from(demo::REG_STATUS));
    let decoded = demo::Registers { ident, control, status };
    if !decoded.matches() {
        warn!(target: "demo", "unexpected ident {ident:#x}");
        return false;
    }
    mmio::write32(base + u64::from(demo::REG_CONTROL), decoded.enabled());
    info!(target: "demo", "attached at {} status {status:#x}", device.info.address);
    true
}
```

`mmio::ioremap` maps device memory with the requested cache type and returns an
`IoMapping` that owns a fresh virtual range with one unmapped guard page on each
side. Keep the `IoMapping` alive for as long as the registers are used; dropping
it is the detach path and unmaps the pages. Never use the direct map for device
registers: it is cacheable and the compiler/CPU may reorder or coalesce accesses.

## 4. Add an interrupt

The device raises MSI-X vector 0. Allocate a kernel vector, register the
handler **before** enabling the interrupt, then program the capability:

```rust
fn on_interrupt() {
    // Read the device's status register to acknowledge the source. MMIO
    // reads/writes are volatile through `mmio`.
}

pub fn init(index: usize) -> bool {
    // ... as above ...
    let Some(vector) = pci::allocate_vector() else {
        return false;
    };
    if !pci::register_handler(vector, on_interrupt) {
        return false;
    }
    match pci::enable_msi(&device, vector) {
        Some(MsiKind::Msix) | Some(MsiKind::Msi) => {}
        Some(MsiKind::Legacy) => {
            warn!(target: "demo", "no message interrupt; polling status");
        }
        None => return false,
    }
    true
}
```

`enable_msi` programs the MSI-X table entries (or the MSI capability) with the
boot CPU's local APIC id and the allocated vector. The trap dispatcher sends EOI
after the handler returns. If no message interrupt is available, the driver
must poll with a timeout rather than depend on an unprogrammed INTx pin.

## 5. Register the driver

Drivers are registered in guess order, before probing:

```rust
pci::register_driver(virtio_blk::driver());
pci::register_driver(nvme::driver());
pci::register_driver(demo::driver());
let attached = pci::probe_drivers();
info!(target: "driver", "{} driver(s) attached", attached);
```

The boot log then contains a line such as:

```text
INFO  driver: demo attached to 00:04.0
```

and the lspci table already shows the function because enumeration happens
before probing.

## 6. Test it

Host tests cover the register decoder:

```bash
cargo test -p centaur-demo
```

For an end-to-end test, boot QEMU with the virtual device attached and add a
`qtest` case that expects a marker such as `QTEST: demo ok`. The qtest helper
already accepts extra QEMU arguments:

```rust
run_qtest_full(
    "demo",
    &["qtest-demo"],
    &["QTEST: demo ok"],
    51,
    None,
    &["-device".into(), "demo".into()],
    true,
    None,
    60,
)
```

The kernel-side test should check the identification value, write and read a
register, raise an interrupt, and verify that the handler observed it. Print a
single `QTEST: demo ok` marker only after all checks pass.

## Checklist

- [ ] Registers and decoding live in a `no_std` crate with host tests.
- [ ] The driver matches a precise vendor/device or class rule.
- [ ] BARs are mapped through `mmio::ioremap`, never the direct map, and the
      returned `IoMapping` is stored so a detach unmaps it.
- [ ] The handler is registered before MSI/MSI-X is enabled.
- [ ] MMIO accesses use the volatile helpers.
- [ ] A failed probe returns `false` and leaves enumeration running.
- [ ] The gate gains a `qtest` case with a serial marker and exit code.

That is the whole pattern. virtio-blk adds a split virtqueue and DMA buffers;
NVMe adds queue pairs and PRP lists. The boundary between "what the device
means" (host-tested crate) and "how the CPU talks to it" (kernel glue) stays the
same.
