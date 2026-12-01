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
/// Virtual base of the first I/O APIC window, or zero.
static IOAPIC_BASE: AtomicU64 = AtomicU64::new(0);
/// Owns the first I/O APIC mapping.
static IOAPIC_MAPPING: IrqSpinLock<Option<IoMapping>> = IrqSpinLock::new(None);
/// Redirection-table index for each ISA IRQ, or `u32::MAX` when unmapped.
static IRQ_ENTRY: [AtomicU32; 16] = [const { AtomicU32::new(u32::MAX) }; 16];
/// Bring up the local APIC and I/O APIC. Returns `false` when the platform has
/// no usable APIC description.
pub fn init(acpi: &AcpiInfo) -> bool {
    if !acpi.madt_found || acpi.lapic_address == 0 {
        warn!(target: "apic", "no usable MADT; interrupts stay disabled");
        return false;
    }

    disable_pic();

    if features::features().x2apic {
        bootstep!(10, "x2apic-before");
        enable_x2apic();
        bootstep!(11, "x2apic-after");
    } else {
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

    init_ioapic(acpi);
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
            // SAFETY: `base` is the HHDM mapping of the local APIC MMIO page
            // and `register` is one of its documented 32-bit registers.
            unsafe { core::ptr::read_volatile((base + u64::from(register)) as *const u32) }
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
            // SAFETY: `base` is the HHDM mapping of the local APIC MMIO page
            // and `register` is one of its documented 32-bit registers.
            unsafe {
                core::ptr::write_volatile((base + u64::from(register)) as *mut u32, value);
            }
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

/// Send a fixed interrupt to one CPU.
///
/// Returns `false` when the APIC is not enabled or the destination is invalid.
/// The delivery-status poll is bounded so a wedged LAPIC cannot hang a panic.
pub fn send_ipi(destination: u32, vector: u8) -> bool {
    if destination == 0xFF {
        return false;
    }
    let low = u64::from(vector) | u64::from(ICR_ASSERT);
    send(destination, low)
}

/// Send an NMI to one CPU.
pub fn send_nmi(destination: u32) -> bool {
    if destination == 0xFF {
        return false;
    }
    send(destination, u64::from(ICR_NMI))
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
/// The destination encoding differs between modes: x2APIC puts it in the low
/// byte of the 64-bit command's upper half, while the xAPIC `ICR2` MMIO
/// register keeps it in bits 24..31 of that dword.
fn send(destination: u32, low: u64) -> bool {
    match Mode::from_u8(MODE.load(Ordering::Acquire)) {
        Mode::X2Apic => {
            cpu::wrmsr(X2APIC_ICR, (u64::from(destination) << 32) | low);
            true
        }
        Mode::XApic => {
            let high = (destination & 0xFF) << 24;
            send_xapic(high, low as u32)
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
    // SAFETY: `base` is the HHDM mapping of the local APIC page and the ICR
    // registers are architecture-defined 32-bit MMIO registers.
    unsafe {
        core::ptr::write_volatile((base + u64::from(LAPIC_ICR_HIGH)) as *mut u32, high);
        core::ptr::write_volatile((base + u64::from(LAPIC_ICR_LOW)) as *mut u32, low);
        for _ in 0..1_000_000u32 {
            let status = core::ptr::read_volatile((base + u64::from(LAPIC_ICR_LOW)) as *const u32);
            if status & ICR_DELIVERY_PENDING == 0 {
                return true;
            }
            core::hint::spin_loop();
        }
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

/// Program the first I/O APIC's redirection table.
fn init_ioapic(acpi: &AcpiInfo) {
    let Some(ioapic) = acpi.ioapic else {
        warn!(target: "apic", "no I/O APIC in the MADT");
        return;
    };
    let Some(mapping) = mmio::ioremap(ioapic.address, PAGE_SIZE, CacheType::Uncached) else {
        warn!(target: "apic", "cannot map the I/O APIC at {:#x}", ioapic.address);
        return;
    };
    let base = mapping.base();
    IOAPIC_BASE.store(base, Ordering::Release);
    *IOAPIC_MAPPING.lock() = Some(mapping);
    let version = ioapic_read(base, IOAPIC_VERSION);
    let max_entry = ((version >> 16) & 0xFF) as u8;

    // Mask every redirection entry before programming the ISA mappings. The
    // redirection table starts at register 0x10, two registers per entry.
    for entry in 0..=max_entry {
        let low = IOAPIC_REDIRECTION + u32::from(entry) * 2;
        ioapic_write(base, low, 1 << 16);
        ioapic_write(base, low + 1, 0);
    }

    // Program the legacy ISA IRQs. Overrides may move an IRQ to another GSI;
    // polarity and trigger mode come from the override flags. Entries stay
    // masked until a device driver claims them.
    for irq in 0..16u8 {
        let iso = acpi.iso_for(irq);
        let gsi = iso.map_or(u32::from(irq), |iso| iso.gsi);
        let flags = iso.map_or(0, |iso| iso.flags);
        if gsi < ioapic.gsi_base {
            warn!(
                target: "apic",
                "ISA IRQ {} maps below I/O APIC GSI base {}",
                irq,
                ioapic.gsi_base
            );
            continue;
        }
        let index = gsi - ioapic.gsi_base;
        if index > u32::from(max_entry) {
            warn!(target: "apic", "GSI {} outside I/O APIC range", gsi);
            continue;
        }
        let mut entry = u64::from(0x20 + irq) | (1 << 16); // masked, fixed, physical
        if flags & 1 != 0 {
            entry |= 1 << 13; // active low
        }
        if flags & 2 != 0 {
            entry |= 1 << 15; // level triggered
        }
        entry |= (u64::from(id()) & 0xFF) << 56;
        let low = IOAPIC_REDIRECTION + index * 2;
        ioapic_write(base, low, entry as u32);
        ioapic_write(base, low + 1, (entry >> 32) as u32);
        IRQ_ENTRY[irq as usize].store(index, Ordering::Release);
        if let Some(iso) = iso {
            info!(
                target: "apic",
                "I/O APIC: ISA IRQ {} -> GSI {} (vector {:#x}, flags {:#x})",
                irq,
                iso.gsi,
                0x20 + irq,
                iso.flags
            );
        }
    }

    info!(
        target: "apic",
        "I/O APIC id {} at {:#x}: {} redirection entries, all masked",
        ioapic.id,
        ioapic.address,
        u16::from(max_entry) + 1
    );
}

/// Unmask one ISA IRQ and route it to `vector`.
///
/// The polarity and trigger mode programmed by [`init_ioapic`] are preserved;
/// only the vector and the mask bit change. Returns `false` when the IRQ has no
/// redirection entry on the first I/O APIC.
pub fn route_isa_irq(irq: u8, vector: u8) -> bool {
    let Some(entry) = IRQ_ENTRY.get(irq as usize) else {
        return false;
    };
    let index = entry.load(Ordering::Acquire);
    let base = IOAPIC_BASE.load(Ordering::Acquire);
    if index == u32::MAX || base == 0 {
        return false;
    }
    let low_register = IOAPIC_REDIRECTION + index * 2;
    let low = ioapic_read(base, low_register);
    let high = ioapic_read(base, low_register + 1);
    let low = (low & !0xFF) | u32::from(vector);
    let low = low & !(1 << 16); // unmask
    ioapic_write(base, low_register, low);
    ioapic_write(base, low_register + 1, high);
    let readback = ioapic_read(base, low_register);
    info!(
        target: "apic",
        "I/O APIC: ISA IRQ {} routed to vector {:#x} (entry {:#x}, mask {})",
        irq,
        vector,
        readback,
        readback >> 16 & 1
    );
    true
}

/// Read an I/O APIC register.
fn ioapic_read(base: u64, register: u32) -> u32 {
    // SAFETY: `base` is the HHDM mapping of the I/O APIC's two-register window;
    // the offsets are the architecture-defined selection and data registers.
    unsafe {
        core::ptr::write_volatile((base + IOAPIC_IOREGSEL) as *mut u32, register);
        core::ptr::read_volatile((base + IOAPIC_IOWIN) as *const u32)
    }
}

/// Write an I/O APIC register.
fn ioapic_write(base: u64, register: u32, value: u32) {
    // SAFETY: as in `ioapic_read`; the caller passes a valid redirection-table
    // index and the corresponding low/high half.
    unsafe {
        core::ptr::write_volatile((base + IOAPIC_IOREGSEL) as *mut u32, register);
        core::ptr::write_volatile((base + IOAPIC_IOWIN) as *mut u32, value);
    }
}
