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

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};

use centaur_acpi::{Fadt, GenericAddress};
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

/// Record the FADT power-management registers.
pub fn init(fadt: Option<&Fadt>) {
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
/// The S5 `SLP_TYP` value comes from firmware AML that Phase 6 does not parse.
/// Real hardware conventionally uses 5; QEMU's ICH9 uses 0. Both are tried in
/// turn, which is safe because a successful write powers the machine off before
/// the next one executes.
pub fn shutdown() -> ! {
    info!(target: "power", "ACPI S5 shutdown requested");
    let pm1a = PM1A_CONTROL.load(Ordering::Acquire);
    let pm1b = PM1B_CONTROL.load(Ordering::Acquire);
    for sleep_type in [SLP_TYP_S5, 0] {
        let value = sleep_type | SLP_EN;
        if pm1a != 0 && pm1a <= u32::from(u16::MAX) {
            // SAFETY: the FADT names a 16-bit I/O register; SLP_TYP|SLP_EN is
            // the documented shutdown sequence.
            cpu::outw(pm1a as u16, value);
            cpu::io_wait();
        }
        if pm1b != 0 && pm1b <= u32::from(u16::MAX) {
            // SAFETY: as above, for the optional secondary PM1 block.
            cpu::outw(pm1b as u16, value);
            cpu::io_wait();
        }
        if pm1a == 0 || pm1a > u32::from(u16::MAX) || pm1a == u32::from(QEMU_PM1A_CONTROL) {
            // QEMU's q35 port, and the last resort for boards without PM1a.
            cpu::outw(QEMU_PM1A_CONTROL, value);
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
