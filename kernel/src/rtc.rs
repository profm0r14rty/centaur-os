//! CMOS real-time clock access.
//!
//! Reading the CMOS is delicate: the update-in-progress bit must be clear, the
//! NMI-disable bit must be set while selecting a register, and the fields must
//! be read twice and compared because an update can begin between reads. The
//! decode itself lives in [`centaur_time::rtc`] and is host-tested.

use core::sync::atomic::{AtomicU8, Ordering};

use centaur_acpi::Fadt;
use centaur_log::{info, warn};
use centaur_time::rtc::{self, RawCmos, WallClock};

use crate::cpu;

/// CMOS index port.
const CMOS_INDEX: u16 = 0x70;
/// CMOS data port.
const CMOS_DATA: u16 = 0x71;
/// NMI disable bit in the index port.
const NMI_DISABLE: u8 = 0x80;
/// Status register A (update-in-progress bit).
const REG_STATUS_A: u8 = 0x0A;
/// Status register B (format flags).
const REG_STATUS_B: u8 = 0x0B;
/// Bounded poll count for the update-in-progress bit.
const UIP_POLL_LIMIT: u32 = 100_000;

/// FADT century register index, or zero when unavailable.
static CENTURY_INDEX: AtomicU8 = AtomicU8::new(0);

/// Record the FADT century register and log one wall-clock snapshot.
pub fn init(fadt: Option<&Fadt>) -> bool {
    if let Some(fadt) = fadt {
        CENTURY_INDEX.store(fadt.century_index, Ordering::Release);
    }
    let Some(clock) = crate::time::wall_clock() else {
        warn!(target: "rtc", "cannot read a stable wall clock");
        return false;
    };
    info!(target: "rtc", "CMOS wall clock: {}", clock);
    crate::kprintln!("QTEST: rtc ok {}", clock);
    true
}

/// Return the current CMOS wall clock.
pub fn wall_clock() -> Option<WallClock> {
    // Two identical samples prove no update started between them.
    let first = read_sample()?;
    for _ in 0..8 {
        let second = read_sample()?;
        if first == second {
            return rtc::decode(&second);
        }
    }
    None
}

/// Wait for UIP to clear, then read one stable-looking sample.
fn read_sample() -> Option<RawCmos> {
    for _ in 0..UIP_POLL_LIMIT {
        if read_register(REG_STATUS_A) & 0x80 == 0 {
            break;
        }
        cpu::io_wait();
    }
    let century_index = CENTURY_INDEX.load(Ordering::Acquire);
    Some(RawCmos {
        second: read_register(0x00),
        minute: read_register(0x02),
        hour: read_register(0x04),
        day: read_register(0x07),
        month: read_register(0x08),
        year: read_register(0x09),
        century: if century_index == 0 {
            0
        } else {
            read_register(century_index)
        },
        status_b: read_register(REG_STATUS_B),
    })
}

/// Read one CMOS register, disabling NMI while the index is selected.
fn read_register(index: u8) -> u8 {
    cpu::outb(CMOS_INDEX, NMI_DISABLE | (index & 0x7F));
    cpu::io_wait();
    cpu::inb(CMOS_DATA)
}
