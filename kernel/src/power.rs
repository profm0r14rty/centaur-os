//! ACPI power management: S5 shutdown and reset.
//!
//! Shutdown writes the S5 `SLP_TYP` value and `SLP_EN` to the FADT's PM1a
//! control block, and to PM1b when firmware describes one. QEMU's q35 machine
//! exposes PM1a at port `0x604`; a platform without a usable FADT falls back to
//! that port explicitly, then to a halted CPU.
//!
//! Reset uses the FADT reset register (I/O or memory space), then the 8042
//! reset pulse, and finally a triple fault. Every step is best-effort; the
//! function never returns on a working platform.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

use centaur_acpi::{Fadt, GenericAddress, SleepTypes};
use centaur_log::{info, warn};

use crate::cpu;

/// ACPI `SLP_TYP` for the S5 (soft off) state on the machines we support.
const SLP_TYP_S5: u16 = 5 << 10;
/// ACPI `SLP_EN`.
const SLP_EN: u16 = 1 << 13;
/// QEMU's q35 PM1a control port (used when the FADT is absent).
const QEMU_PM1A_CONTROL: u16 = 0x604;
/// 8042 command port.
const I8042_COMMAND: u16 = 0x64;
/// 8042 reset pulse.
const I8042_RESET: u8 = 0xFE;

/// PM1a control block port, or zero.
static PM1A_CONTROL: AtomicU32 = AtomicU32::new(0);
/// PM1b control block port, or zero.
static PM1B_CONTROL: AtomicU32 = AtomicU32::new(0);
/// Reset register address.
static RESET_ADDRESS: AtomicU64 = AtomicU64::new(0);
/// Reset register address space.
static RESET_SPACE: AtomicU8 = AtomicU8::new(0xFF);
/// Reset value.
static RESET_VALUE: AtomicU8 = AtomicU8::new(0);
/// Whether the DSDT `_S5` package was found.
static HAS_S5: AtomicBool = AtomicBool::new(false);
/// `SLP_TYP` for PM1a from the DSDT.
static S5_A: AtomicU32 = AtomicU32::new(0);
/// `SLP_TYP` for PM1b from the DSDT.
static S5_B: AtomicU32 = AtomicU32::new(0);

/// Record the FADT power-management registers and the DSDT sleep types.
pub fn init(fadt: Option<&Fadt>, sleep_types: Option<SleepTypes>) {
    if let Some(types) = sleep_types {
        S5_A.store(u32::from(types.sleep_a), Ordering::Release);
        S5_B.store(u32::from(types.sleep_b), Ordering::Release);
        HAS_S5.store(true, Ordering::Release);
        info!(
            target: "power",
            "S5 sleep types from DSDT _S5: PM1a={} PM1b={}",
            types.sleep_a,
            types.sleep_b
        );
        crate::kprintln!("QTEST: s5 a={} b={}", types.sleep_a, types.sleep_b);
    } else {
        crate::kprintln!("QTEST: s5 fallback");
    }
    let Some(fadt) = fadt else {
        warn!(target: "power", "no FADT; shutdown uses the QEMU fallback port");
        return;
    };
    PM1A_CONTROL.store(fadt.pm1a_control_block, Ordering::Release);
    PM1B_CONTROL.store(fadt.pm1b_control_block, Ordering::Release);
    store_reset(&fadt.reset_register, fadt.reset_value);
    info!(
        target: "power",
        "PM1a control {:#x}, PM1b {:#x}, reset {:?} {:#x} value {:#x}",
        fadt.pm1a_control_block,
        fadt.pm1b_control_block,
        fadt.reset_register.address_space,
        fadt.reset_register.address,
        fadt.reset_value,
    );
}

fn store_reset(register: &GenericAddress, value: u8) {
    RESET_ADDRESS.store(register.address, Ordering::Release);
    RESET_SPACE.store(register.address_space, Ordering::Release);
    RESET_VALUE.store(value, Ordering::Release);
}

#[allow(dead_code)] // used by the qtest-shutdown build and a future power syscall
/// Enter S5 (soft off). Never returns on a platform with working ACPI.
///
/// The preferred `SLP_TYP` values come from the DSDT `_S5` package scanned at
/// boot. A platform whose AML the scanner cannot read falls back to the two
/// conventional encodings (5 for real hardware, 0 for QEMU's ICH9). Trying
/// both is safe because a successful write powers the machine off before the
/// next candidate runs.
pub fn shutdown() -> ! {
    info!(target: "power", "ACPI S5 shutdown requested");
    let pm1a = PM1A_CONTROL.load(Ordering::Acquire);
    let pm1b = PM1B_CONTROL.load(Ordering::Acquire);
    let scanned = HAS_S5.load(Ordering::Acquire);
    let scanned_a = S5_A.load(Ordering::Acquire) as u16;
    let scanned_b = S5_B.load(Ordering::Acquire) as u16;
    let candidates = [
        (scanned_a, scanned_b, scanned),
        (SLP_TYP_S5, SLP_TYP_S5, true),
        (0, 0, true),
    ];
    for (sleep_a, sleep_b, enabled) in candidates {
        if !enabled {
            continue;
        }
        let value_a = sleep_a | SLP_EN;
        let value_b = sleep_b | SLP_EN;
        if pm1a != 0 && pm1a <= u32::from(u16::MAX) {
            // SAFETY: the FADT names a 16-bit I/O register; SLP_TYP|SLP_EN is
            // the documented shutdown sequence.
            cpu::outw(pm1a as u16, value_a);
            cpu::io_wait();
        }
        if pm1b != 0 && pm1b <= u32::from(u16::MAX) {
            // SAFETY: as above, for the optional secondary PM1 block.
            cpu::outw(pm1b as u16, value_b);
            cpu::io_wait();
        }
        if pm1a == 0 || pm1a > u32::from(u16::MAX) || pm1a == u32::from(QEMU_PM1A_CONTROL) {
            // QEMU's q35 port, and the last resort for boards without PM1a.
            cpu::outw(QEMU_PM1A_CONTROL, value_a);
            cpu::io_wait();
        }
    }
    warn!(target: "power", "shutdown did not take effect; halting");
    cpu::halt_loop()
}

#[allow(dead_code)] // exported for a future reboot syscall
/// Reset the machine. Never returns on a platform with a working reset path.
pub fn reboot() -> ! {
    info!(target: "power", "reset requested");
    let address = RESET_ADDRESS.load(Ordering::Acquire);
    let space = RESET_SPACE.load(Ordering::Acquire);
    let value = RESET_VALUE.load(Ordering::Acquire);
    if address != 0 {
        match space {
            1 => {
                // SAFETY: the FADT reset register is in I/O space; the reset
                // value and access width are firmware-provided.
                cpu::outb(address as u16, value);
                cpu::io_wait();
            }
            0 => {
                if let Some(mapping) =
                    crate::mmio::ioremap(address, 1, crate::mmio::CacheType::Uncached)
                {
                    crate::mmio::write8(mapping.base(), value);
                    crate::mmio::write_fence();
                }
            }
            _ => {}
        }
    }
    // 8042 reset pulse, then a triple fault if the board ignores it.
    cpu::outb(I8042_COMMAND, I8042_RESET);
    cpu::io_wait();
    warn!(target: "power", "reset did not take effect; forcing a triple fault");
    triple_fault()
}

/// Force a triple fault by loading an empty IDT and raising an exception.
fn triple_fault() -> ! {
    // SAFETY: an IDT limit of zero and base zero makes the next interrupt a
    // triple fault, which the CPU turns into a reset. This is the documented
    // last resort when the platform ignores both ACPI and the 8042 pulse.
    unsafe {
        core::arch::asm!(
            "lidt [{}]",
            in(reg) &[0u8; 10] as *const _,
            options(nostack, preserves_flags),
        );
        core::arch::asm!("int3", options(nomem, nostack, preserves_flags));
    }
    cpu::halt_loop()
}
