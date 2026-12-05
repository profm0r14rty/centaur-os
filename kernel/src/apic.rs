//! 8259 PIC shutdown, local APIC, and I/O APIC bring-up.
//!
//! The legacy PIC is remapped away from the exception vectors, then fully
//! masked; all further interrupts come through the local APIC. The local APIC
//! is driven through x2APIC MSRs when CPUID advertises x2APIC, and through its
//! memory-mapped registers otherwise. The I/O APIC redirection table is
//! programmed through a per-device uncached mapping, applying MADT interrupt
//! source overrides for polarity and trigger mode.
//!
//! MMIO is accessed with volatile reads and writes through
//! [`crate::mmio::ioremap`]. The local APIC and I/O APIC mappings are kept for
//! the lifetime of the kernel; they are platform devices and never detach.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};

use centaur_acpi::MAX_IOAPICS;
use centaur_cpu::{ioapic_destination, x2apic_icr, xapic_icr_high};
use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_mm::PAGE_SIZE;

use crate::acpi::AcpiInfo;
use crate::cpu;
use crate::features;
use crate::mmio::{self, CacheType, IoMapping};
use crate::timer::TIMER_VECTOR;

/// `IA32_APIC_BASE` MSR.
const APIC_BASE_MSR: u32 = 0x1B;
/// APIC base address mask (bits 12..35).
const APIC_BASE_MASK: u64 = 0x0000_00FF_FFFF_F000;
/// `IA32_APIC_BASE` global enable.
const APIC_GLOBAL_ENABLE: u64 = 1 << 11;
/// `IA32_APIC_BASE` x2APIC enable.
const APIC_X2APIC_ENABLE: u64 = 1 << 10;
/// Base of the x2APIC MSR range.
const X2APIC_MSR_BASE: u32 = 0x800;
/// x2APIC interrupt-command register.
const X2APIC_ICR: u32 = 0x830;
/// xAPIC ICR delivery-status bit.
const ICR_DELIVERY_PENDING: u32 = 1 << 12;
/// ICR level-assert bit (required for fixed IPIs on xAPIC).
const ICR_ASSERT: u32 = 1 << 14;
/// Delivery mode: NMI (4 << 8).
const ICR_NMI: u32 = 4 << 8;
/// Destination shorthand: all excluding self (3 << 18).
const ICR_ALL_BUT_SELF: u32 = 3 << 18;

/// Local APIC register offsets.
const LAPIC_ID: u32 = 0x020;
const LAPIC_TPR: u32 = 0x080;
const LAPIC_EOI: u32 = 0x0B0;
const LAPIC_SVR: u32 = 0x0F0;
const LAPIC_ESR: u32 = 0x280;
const LAPIC_LVT_TIMER: u32 = 0x320;
const LAPIC_LVT_ERROR: u32 = 0x370;
const LAPIC_ICR_LOW: u32 = 0x300;
const LAPIC_ICR_HIGH: u32 = 0x310;
const LAPIC_TIMER_INITIAL: u32 = 0x380;
const LAPIC_TIMER_CURRENT: u32 = 0x390;
const LAPIC_TIMER_DIVIDE: u32 = 0x3E0;

/// I/O APIC register window.
const IOAPIC_IOREGSEL: u64 = 0x00;
const IOAPIC_IOWIN: u64 = 0x10;
/// I/O APIC version register.
const IOAPIC_VERSION: u32 = 0x01;
/// First redirection-table register (low half of entry zero).
const IOAPIC_REDIRECTION: u32 = 0x10;

/// APIC mode selected at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// APIC disabled.
    None = 0,
    /// Memory-mapped xAPIC.
    XApic = 1,
    /// MSR-based x2APIC.
    X2Apic = 2,
}

impl Mode {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Mode::XApic,
            2 => Mode::X2Apic,
            _ => Mode::None,
        }
    }
}

/// Selected APIC mode.
static MODE: AtomicU8 = AtomicU8::new(Mode::None as u8);
/// Virtual base of the xAPIC MMIO window.
static LAPIC_BASE: AtomicU64 = AtomicU64::new(0);
/// Owns the xAPIC mapping so it is never unmapped while MP code uses it.
static LAPIC_MAPPING: IrqSpinLock<Option<IoMapping>> = IrqSpinLock::new(None);
/// Boot processor APIC id.
static LAPIC_ID_VALUE: AtomicU32 = AtomicU32::new(0);
/// Virtual base of each I/O APIC window, or zero when not mapped.
static IOAPIC_BASE: [AtomicU64; MAX_IOAPICS] = [const { AtomicU64::new(0) }; MAX_IOAPICS];
/// Highest redirection-table index on each I/O APIC.
static IOAPIC_MAX_ENTRY: [AtomicU32; MAX_IOAPICS] = [const { AtomicU32::new(0) }; MAX_IOAPICS];
/// Owns every I/O APIC mapping.
static IOAPIC_MAPPING: IrqSpinLock<[Option<IoMapping>; MAX_IOAPICS]> =
    IrqSpinLock::new([const { None }; MAX_IOAPICS]);
/// I/O APIC slot owning each ISA IRQ, or `0xFF` when unmapped.
static IRQ_IOAPIC: [AtomicU8; 16] = [const { AtomicU8::new(0xFF) }; 16];
/// Redirection-table pin for each ISA IRQ, or `u32::MAX` when unmapped.
static IRQ_ENTRY: [AtomicU32; 16] = [const { AtomicU32::new(u32::MAX) }; 16];
/// Bring up the local APIC and I/O APIC. Returns `false` when the platform has
/// no usable APIC description.
pub fn init(acpi: &AcpiInfo) -> bool {
    if !acpi.madt_found || acpi.lapic_address == 0 {
        warn!(target: "apic", "no usable MADT; interrupts stay disabled");
        return false;
    }

    disable_pic();

    if features::features().x2apic && !crate::bootopts::nox2apic() && acpi.lapic_count <= 1 {
        bootstep!(10, "x2apic-before");
        enable_x2apic();
        bootstep!(11, "x2apic-after");
    } else {
        if features::features().x2apic && acpi.lapic_count > 1 {
            warn!(
                target: "apic",
                "x2APIC disabled for this boot: {} CPUs will be started through the memory-mapped local APIC",
                acpi.lapic_count
            );
        }
        bootstep!(10, "xapic-before");
        enable_xapic(acpi);
        bootstep!(11, "xapic-after");
    }

    if MODE.load(Ordering::Acquire) == Mode::None as u8 {
        warn!(target: "apic", "local APIC could not be enabled");
        return false;
    }

    // Enable the spurious vector and accept all priorities.
    write(LAPIC_SVR, 0x100 | 0xFF);
    write(LAPIC_TPR, 0);
    // Route APIC errors to the dispatcher.
    write(LAPIC_LVT_ERROR, 0xFE);
    // The timer starts masked and is configured by `timer::init`.
    write(LAPIC_LVT_TIMER, u32::from(TIMER_VECTOR) | (1 << 16));
    write(LAPIC_TIMER_DIVIDE, 0b1011); // divide by 1

    let mode = Mode::from_u8(MODE.load(Ordering::Acquire));
    info!(
        target: "apic",
        "local APIC enabled in {:?} mode, id {}, base {:#x}, spurious vector 0xff",
        mode,
        id(),
        LAPIC_BASE.load(Ordering::Acquire),
    );

    crate::kqtest!(
        "QTEST: apic {}",
        match mode {
            Mode::X2Apic => "x2apic",
            Mode::XApic => "xapic",
            Mode::None => "none",
        }
    );
    init_ioapic(acpi);
    crate::kqtest!("QTEST: ioapic count={}", acpi.ioapics.len());
    true
}

/// Enable x2APIC through the APIC-base MSR.
fn enable_x2apic() {
    let base = cpu::rdmsr(APIC_BASE_MSR);
    let value = base | APIC_GLOBAL_ENABLE | APIC_X2APIC_ENABLE;
    cpu::wrmsr(APIC_BASE_MSR, value);
    MODE.store(Mode::X2Apic as u8, Ordering::Release);
    let id = (cpu::rdmsr(X2APIC_MSR_BASE + (LAPIC_ID >> 4)) & 0xFFFF_FFFF) as u32;
    LAPIC_ID_VALUE.store(id, Ordering::Release);
}

/// Enable memory-mapped xAPIC mode.
fn enable_xapic(acpi: &AcpiInfo) {
    let base = cpu::rdmsr(APIC_BASE_MSR);
    let mut physical = base & APIC_BASE_MASK;
    if physical == 0 {
        physical = acpi.lapic_address;
    }
    // Preserve the reserved bits, install the chosen base, enable the APIC, and
    // clear x2APIC if the firmware left it set.
    let value = (base & !APIC_BASE_MASK) | (physical & APIC_BASE_MASK) | APIC_GLOBAL_ENABLE;
    let value = value & !APIC_X2APIC_ENABLE;
    cpu::wrmsr(APIC_BASE_MSR, value);

    let Some(mapping) = mmio::ioremap(physical, PAGE_SIZE, CacheType::Uncached) else {
        warn!(target: "apic", "cannot map the local APIC at {:#x}", physical);
        return;
    };
    let virtual_base = mapping.base();
    LAPIC_BASE.store(virtual_base, Ordering::Release);
    *LAPIC_MAPPING.lock() = Some(mapping);
    MODE.store(Mode::XApic as u8, Ordering::Release);
    let id = read(LAPIC_ID) >> 24;
    LAPIC_ID_VALUE.store(id, Ordering::Release);
}

/// Name of the selected local-APIC mode, for diagnostics.
pub fn mode_name() -> &'static str {
    match Mode::from_u8(MODE.load(Ordering::Acquire)) {
        Mode::X2Apic => "x2apic",
        Mode::XApic => "xapic",
        Mode::None => "none",
    }
}

/// Return the boot processor APIC id.
pub fn id() -> u32 {
    LAPIC_ID_VALUE.load(Ordering::Acquire)
}

/// Read this CPU's own APIC id from the local APIC.
pub fn local_id() -> u32 {
    match Mode::from_u8(MODE.load(Ordering::Acquire)) {
        Mode::X2Apic => (cpu::rdmsr(X2APIC_MSR_BASE + (LAPIC_ID >> 4)) & 0xFFFF_FFFF) as u32,
        Mode::XApic => read(LAPIC_ID) >> 24,
        Mode::None => 0,
    }
}

/// Bring up the local APIC on an application processor.
///
/// The BSP already selected the mode in [`init`]; this only enables the local
/// unit, installs the spurious vector, and leaves the timer masked. It never
/// touches the I/O APIC. Returns `false` when the BSP never enabled an APIC.
pub fn init_ap() -> bool {
    let mode = Mode::from_u8(MODE.load(Ordering::Acquire));
    if mode == Mode::None {
        return false;
    }

    // Keep the firmware-assigned base but force the mode the BSP uses. Limine
    // starts APs with the same APIC base; only the enable bits need attention.
    let mut base = cpu::rdmsr(APIC_BASE_MSR);
    base |= APIC_GLOBAL_ENABLE;
    match mode {
        Mode::X2Apic => base |= APIC_X2APIC_ENABLE,
        Mode::XApic => base &= !APIC_X2APIC_ENABLE,
        Mode::None => {}
    }
    cpu::wrmsr(APIC_BASE_MSR, base);

    // Enable the spurious vector and accept all priorities.
    write(LAPIC_SVR, 0x100 | 0xFF);
    write(LAPIC_TPR, 0);
    // Route APIC errors to the dispatcher.
    write(LAPIC_LVT_ERROR, 0xFE);
    // APs do not run the periodic timer; the BSP owns it until the SMP
    // scheduler work gives every CPU its own tick.
    timer_init_masked();
    info!(
        target: "apic",
        "cpu {} local APIC ready in {:?} mode, id {}",
        crate::percpu::cpu_id(),
        mode,
        local_id(),
    );
    true
}

/// Read a local APIC register.
fn read(register: u32) -> u32 {
    match Mode::from_u8(MODE.load(Ordering::Acquire)) {
        Mode::X2Apic => cpu::rdmsr(X2APIC_MSR_BASE + (register >> 4)) as u32,
        Mode::XApic => {
            let base = LAPIC_BASE.load(Ordering::Acquire);
            if base == 0 {
                return 0;
            }
            mmio::read32(base + u64::from(register))
        }
        Mode::None => 0,
    }
}

/// Write a local APIC register.
fn write(register: u32, value: u32) {
    match Mode::from_u8(MODE.load(Ordering::Acquire)) {
        Mode::X2Apic => cpu::wrmsr(X2APIC_MSR_BASE + (register >> 4), u64::from(value)),
        Mode::XApic => {
            let base = LAPIC_BASE.load(Ordering::Acquire);
            if base == 0 {
                return;
            }
            mmio::write32(base + u64::from(register), value);
        }
        Mode::None => {}
    }
}

/// Signal end-of-interrupt to the local APIC.
pub fn eoi() {
    write(LAPIC_EOI, 0);
}

/// Report and clear an APIC error.
pub fn handle_error() {
    let esr = read(LAPIC_ESR);
    warn!(target: "apic", "local APIC error, ESR {:#x}", esr);
    eoi();
}

/// Configure the LAPIC timer in masked one-shot mode, stopped.
pub fn timer_init_masked() {
    write(LAPIC_TIMER_DIVIDE, 0b1011); // divide by 1
    write(LAPIC_LVT_TIMER, u32::from(TIMER_VECTOR) | (1 << 16));
    write(LAPIC_TIMER_INITIAL, 0);
}

/// Start a masked one-shot countdown for calibration.
pub fn timer_start_one_shot(count: u32) {
    write(LAPIC_LVT_TIMER, u32::from(TIMER_VECTOR) | (1 << 16));
    write(LAPIC_TIMER_INITIAL, count);
}

/// Read the current timer count.
pub fn timer_current() -> u32 {
    read(LAPIC_TIMER_CURRENT)
}

/// Stop the timer.
pub fn timer_stop() {
    write(LAPIC_TIMER_INITIAL, 0);
}

/// Start the periodic timer.
pub fn timer_start_periodic(count: u32) {
    write(LAPIC_LVT_TIMER, u32::from(TIMER_VECTOR) | (1 << 17));
    write(LAPIC_TIMER_INITIAL, count);
}

/// Put the LAPIC timer in TSC-deadline mode, unmasked.
///
/// The actual deadline is armed by writing `IA32_TSC_DEADLINE`; the LVT entry
/// only selects the vector and the mode (`bits 18:17 == 10b`), leaving the
/// mask bit (16) clear.
pub fn timer_start_deadline() {
    write(LAPIC_LVT_TIMER, u32::from(TIMER_VECTOR) | (2 << 17));
}

/// Send a fixed interrupt to one CPU.
///
/// Returns `false` when the APIC is not enabled or the destination is invalid.
/// The delivery-status poll is bounded so a wedged LAPIC cannot hang a panic.
pub fn send_ipi(destination: u32, vector: u8) -> bool {
    send(destination, u32::from(vector) | ICR_ASSERT)
}

/// Send an NMI to one CPU.
pub fn send_nmi(destination: u32) -> bool {
    send(destination, ICR_NMI)
}

/// Broadcast an NMI to every other CPU.
pub fn broadcast_nmi() -> bool {
    match Mode::from_u8(MODE.load(Ordering::Acquire)) {
        Mode::X2Apic => {
            cpu::wrmsr(X2APIC_ICR, u64::from(ICR_NMI | ICR_ALL_BUT_SELF));
            true
        }
        Mode::XApic => broadcast(ICR_NMI | ICR_ALL_BUT_SELF),
        Mode::None => false,
    }
}

/// Write one ICR command and wait for delivery to be accepted.
///
/// x2APIC carries a full 32-bit destination in bits 63..32 of the MSR, so ids
/// above 255 work. xAPIC keeps the destination in bits 31..24 of `ICR2`; ids
/// that do not fit (including the broadcast id 255 as a *unicast* target) are
/// rejected. The local APIC filters its own id, so a broadcast is expressed
/// with the destination-shorthand bits, not a destination field.
fn send(destination: u32, low: u32) -> bool {
    match Mode::from_u8(MODE.load(Ordering::Acquire)) {
        Mode::X2Apic => {
            cpu::wrmsr(X2APIC_ICR, x2apic_icr(destination, low));
            true
        }
        Mode::XApic => {
            let Some(high) = xapic_icr_high(destination) else {
                return false;
            };
            send_xapic(high, low)
        }
        Mode::None => false,
    }
}

/// Broadcast an NMI with destination shorthand "all excluding self".
fn broadcast(command_low: u32) -> bool {
    send_xapic(0, command_low)
}

fn send_xapic(high: u32, low: u32) -> bool {
    let base = LAPIC_BASE.load(Ordering::Acquire);
    if base == 0 {
        return false;
    }
    mmio::write32(base + u64::from(LAPIC_ICR_HIGH), high);
    mmio::write32(base + u64::from(LAPIC_ICR_LOW), low);
    mmio::write_fence();
    for _ in 0..1_000_000u32 {
        let status = mmio::read32(base + u64::from(LAPIC_ICR_LOW));
        if status & ICR_DELIVERY_PENDING == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

/// Remap the 8259 PIC away from the exception vectors and mask every line.
fn disable_pic() {
    // ICW1: initialise, expect ICW4.
    cpu::outb(0x20, 0x11);
    cpu::io_wait();
    cpu::outb(0xA0, 0x11);
    cpu::io_wait();
    // ICW2: vector offsets (master 0x20, slave 0x28).
    cpu::outb(0x21, 0x20);
    cpu::io_wait();
    cpu::outb(0xA1, 0x28);
    cpu::io_wait();
    // ICW3: slave on master IRQ2.
    cpu::outb(0x21, 0x04);
    cpu::io_wait();
    cpu::outb(0xA1, 0x02);
    cpu::io_wait();
    // ICW4: 8086 mode.
    cpu::outb(0x21, 0x01);
    cpu::io_wait();
    cpu::outb(0xA1, 0x01);
    cpu::io_wait();
    // OCW1: mask all sources on both PICs.
    cpu::outb(0x21, 0xFF);
    cpu::outb(0xA1, 0xFF);
    info!(target: "apic", "8259 PIC remapped to 0x20/0x28 and fully masked");
}

/// Program every I/O APIC's redirection table and route the legacy ISA IRQs.
///
/// Each MADT I/O APIC gets its own guarded mapping and its own full table of
/// masked entries. An ISA IRQ is then routed through the MADT interrupt-source
/// override to a GSI, and the GSI is split into (I/O APIC, pin) by
/// [`centaur_acpi::IoApicSet::locate`]. The destination is the boot CPU's APIC
/// id; ids above 254 cannot be encoded in an RTE and leave the entry masked
/// (the local APIC timer does not need the I/O APIC).
fn init_ioapic(acpi: &AcpiInfo) {
    if crate::bootopts::noapic() {
        warn!(target: "apic", "noapic: I/O APIC programming disabled");
        return;
    }
    if acpi.ioapics.is_empty() {
        warn!(target: "apic", "no I/O APIC in the MADT");
        return;
    }
    let Some(destination) = ioapic_destination(id()) else {
        warn!(
            target: "apic",
            "boot APIC id {} cannot be targeted by an I/O APIC; entries stay masked",
            id()
        );
        return;
    };

    let mut mappings: [Option<IoMapping>; MAX_IOAPICS] = [const { None }; MAX_IOAPICS];
    for (slot, ioapic) in acpi.ioapics.iter().enumerate() {
        let Some(mapping) = mmio::ioremap(ioapic.address, PAGE_SIZE, CacheType::Uncached) else {
            warn!(
                target: "apic",
                "cannot map I/O APIC {} at {:#x}",
                ioapic.id,
                ioapic.address
            );
            continue;
        };
        let base = mapping.base();
        mappings[slot] = Some(mapping);
        IOAPIC_BASE[slot].store(base, Ordering::Release);
        let version = ioapic_read(base, IOAPIC_VERSION);
        let max_entry = (version >> 16) & 0xFF;
        IOAPIC_MAX_ENTRY[slot].store(max_entry, Ordering::Release);

        // Mask every redirection entry before programming the ISA mappings.
        for entry in 0..=max_entry {
            let low = IOAPIC_REDIRECTION + entry * 2;
            ioapic_write(base, low, 1 << 16);
            ioapic_write(base, low + 1, 0);
        }
        info!(
            target: "apic",
            "I/O APIC slot {} id {} at {:#x} gsi base {}: {} redirection entries, all masked",
            slot,
            ioapic.id,
            ioapic.address,
            ioapic.gsi_base,
            max_entry + 1
        );
    }
    *IOAPIC_MAPPING.lock() = mappings;

    // Program the legacy ISA IRQs. Overrides may move an IRQ to another GSI;
    // polarity and trigger mode come from the override flags. Entries stay
    // masked until a device driver claims them.
    for irq in 0..16u8 {
        let iso = acpi.iso_for(irq);
        let gsi = iso.map_or(u32::from(irq), |iso| iso.gsi);
        let Some((slot, pin)) = acpi.ioapics.locate(gsi) else {
            warn!(target: "apic", "GSI {} has no I/O APIC", gsi);
            continue;
        };
        let base = IOAPIC_BASE[slot].load(Ordering::Acquire);
        let max_entry = IOAPIC_MAX_ENTRY[slot].load(Ordering::Acquire);
        if base == 0 || pin > max_entry {
            warn!(
                target: "apic",
                "GSI {} maps to pin {} outside I/O APIC slot {}",
                gsi,
                pin,
                slot
            );
            continue;
        }
        let flags = iso.map_or(0, |iso| iso.flags);
        let mut entry = u64::from(0x20 + irq) | (1 << 16); // masked, fixed, physical
        if flags & 1 != 0 {
            entry |= 1 << 13; // active low
        }
        if flags & 2 != 0 {
            entry |= 1 << 15; // level triggered
        }
        entry |= u64::from(destination) << 56;
        let low = IOAPIC_REDIRECTION + pin * 2;
        ioapic_write(base, low, entry as u32);
        ioapic_write(base, low + 1, (entry >> 32) as u32);
        IRQ_IOAPIC[irq as usize].store(slot as u8, Ordering::Release);
        IRQ_ENTRY[irq as usize].store(pin, Ordering::Release);
        if let Some(iso) = iso {
            info!(
                target: "apic",
                "I/O APIC: ISA IRQ {} -> GSI {} (slot {}, pin {}, vector {:#x}, flags {:#x})",
                irq,
                iso.gsi,
                slot,
                pin,
                0x20 + irq,
                iso.flags
            );
        }
    }
}

/// Unmask one ISA IRQ and route it to `vector`.
///
/// The polarity and trigger mode programmed by [`init_ioapic`] are preserved;
/// only the vector and the mask bit change. Returns `false` when the IRQ has no
/// redirection entry on any I/O APIC.
pub fn route_isa_irq(irq: u8, vector: u8) -> bool {
    if crate::bootopts::noapic() {
        return false;
    }
    let Some(entry) = IRQ_ENTRY.get(irq as usize) else {
        return false;
    };
    let slot = IRQ_IOAPIC[irq as usize].load(Ordering::Acquire);
    let pin = entry.load(Ordering::Acquire);
    if usize::from(slot) >= MAX_IOAPICS || pin == u32::MAX {
        return false;
    }
    let base = IOAPIC_BASE[usize::from(slot)].load(Ordering::Acquire);
    if base == 0 {
        return false;
    }
    let low_register = IOAPIC_REDIRECTION + pin * 2;
    let low = ioapic_read(base, low_register);
    let high = ioapic_read(base, low_register + 1);
    let low = (low & !0xFF) | u32::from(vector);
    let low = low & !(1 << 16); // unmask
    ioapic_write(base, low_register, low);
    ioapic_write(base, low_register + 1, high);
    let readback = ioapic_read(base, low_register);
    info!(
        target: "apic",
        "I/O APIC: ISA IRQ {} routed to vector {:#x} (slot {}, pin {}, entry {:#x}, mask {})",
        irq,
        vector,
        slot,
        pin,
        readback,
        readback >> 16 & 1
    );
    true
}

/// Read an I/O APIC register through its owned mapping.
fn ioapic_read(base: u64, register: u32) -> u32 {
    mmio::write32(base + IOAPIC_IOREGSEL, register);
    mmio::read_fence();
    mmio::read32(base + IOAPIC_IOWIN)
}

/// Write an I/O APIC register through its owned mapping.
fn ioapic_write(base: u64, register: u32, value: u32) {
    mmio::write32(base + IOAPIC_IOREGSEL, register);
    mmio::write32(base + IOAPIC_IOWIN, value);
    mmio::write_fence();
}
