//! CMOS real-time-clock decoding.
//!
//! The RTC stores BCD or binary fields, in 12- or 24-hour form, and updates them
//! asynchronously. The kernel reads the registers twice while `UIP` is clear
//! and only accepts a stable pair; this module decodes one such stable sample
//! and validates the calendar fields. It is pure and host-tested so the
//! midnight/noon and century edge cases do not depend on QEMU's clock.

/// One stable snapshot of the CMOS time registers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RawCmos {
    /// Seconds register (`0x00`).
    pub second: u8,
    /// Minutes register (`0x02`).
    pub minute: u8,
    /// Hours register (`0x04`).
    pub hour: u8,
    /// Day-of-month register (`0x07`).
    pub day: u8,
    /// Month register (`0x08`).
    pub month: u8,
    /// Year register (`0x09`).
    pub year: u8,
    /// Century register, or zero when the FADT does not name one.
    pub century: u8,
    /// Status register B (`0x0B`).
    pub status_b: u8,
}

/// A decoded wall-clock time in the local time zone configured in the RTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallClock {
    /// Full year (for example 2026).
    pub year: u16,
    /// Month (`1..=12`).
    pub month: u8,
    /// Day of month (`1..=31`).
    pub day: u8,
    /// Hour (`0..=23`).
    pub hour: u8,
    /// Minute (`0..=59`).
    pub minute: u8,
    /// Second (`0..=59`).
    pub second: u8,
}

impl WallClock {
    /// `true` when every field is inside its calendar range.
    pub fn is_valid(&self) -> bool {
        (1970..=2199).contains(&self.year)
            && (1..=12).contains(&self.month)
            && (1..=31).contains(&self.day)
            && self.hour < 24
            && self.minute < 60
            && self.second < 60
    }
}

impl core::fmt::Display for WallClock {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// Decode a stable CMOS sample.
///
/// Status B bit 2 selects binary mode (otherwise BCD); bit 1 selects 24-hour
/// mode (otherwise 12-hour with bit 7 of the hour as PM). Returns `None` for an
/// impossible calendar value.
pub fn decode(raw: &RawCmos) -> Option<WallClock> {
    let binary = raw.status_b & (1 << 2) != 0;
    let twenty_four_hour = raw.status_b & (1 << 1) != 0;

    let second = decode_field(raw.second, binary)?;
    let minute = decode_field(raw.minute, binary)?;
    let mut hour = decode_field(raw.hour & 0x7F, binary)?;
    if !twenty_four_hour {
        let pm = raw.hour & 0x80 != 0;
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour %= 12;
        if pm {
            hour += 12;
        }
    }
    let day = decode_field(raw.day, binary)?;
    let month = decode_field(raw.month, binary)?;
    let year = decode_field(raw.year, binary)?;

    let century = if raw.century != 0 {
        decode_field(raw.century, binary)?
    } else if raw.year <= 0x69 || year <= 69 {
        20
    } else {
        19
    };
    let full_year = u16::from(century) * 100 + u16::from(year);

    let clock = WallClock {
        year: full_year,
        month,
        day,
        hour,
        minute,
        second,
    };
    if clock.is_valid() {
        Some(clock)
    } else {
        None
    }
}

/// Decode one BCD or binary field.
fn decode_field(value: u8, binary: bool) -> Option<u8> {
    if binary {
        return Some(value);
    }
    let high = value >> 4;
    let low = value & 0x0F;
    if high > 9 || low > 9 {
        return None;
    }
    Some(high * 10 + low)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::ToString;

    fn raw() -> RawCmos {
        RawCmos {
            second: 0x58,
            minute: 0x59,
            hour: 0x23,
            day: 0x31,
            month: 0x12,
            year: 0x26,
            century: 0x20,
            status_b: 0x02, // BCD, 24-hour
        }
    }

    #[test]
    fn bcd_24_hour_snapshot_decodes() {
        let clock = decode(&raw()).expect("valid snapshot");
        assert_eq!(
            clock,
            WallClock {
                year: 2026,
                month: 12,
                day: 31,
                hour: 23,
                minute: 59,
                second: 58,
            }
        );
        assert_eq!(clock.to_string(), "2026-12-31 23:59:58");
    }

    #[test]
    fn twelve_hour_pm_is_converted() {
        let mut sample = raw();
        sample.status_b = 0x00; // BCD, 12-hour
        sample.hour = 0x12 | 0x80; // 12 PM -> 12
        assert_eq!(decode(&sample).map(|clock| clock.hour), Some(12));
        sample.hour = 0x12; // 12 AM -> 0
        assert_eq!(decode(&sample).map(|clock| clock.hour), Some(0));
        sample.hour = 0x09 | 0x80; // 9 PM -> 21
        assert_eq!(decode(&sample).map(|clock| clock.hour), Some(21));
        sample.hour = 0x00; // invalid in 12-hour mode
        assert_eq!(decode(&sample), None);
    }

    #[test]
    fn binary_mode_is_honoured() {
        let mut sample = raw();
        sample.status_b = 0x06; // binary, 24-hour
        sample.second = 58;
        sample.minute = 59;
        sample.hour = 23;
        sample.day = 31;
        sample.month = 12;
        sample.year = 26;
        sample.century = 20;
        assert_eq!(decode(&sample).map(|clock| clock.year), Some(2026));
    }

    #[test]
    fn century_falls_back_when_the_fadt_has_no_century_register() {
        let mut sample = raw();
        sample.century = 0;
        sample.year = 0x26;
        assert_eq!(decode(&sample).map(|clock| clock.year), Some(2026));
        sample.year = 0x99;
        assert_eq!(decode(&sample).map(|clock| clock.year), Some(1999));
    }

    #[test]
    fn impossible_fields_are_rejected() {
        let mut sample = raw();
        sample.second = 0x60;
        assert_eq!(decode(&sample), None);
        sample = raw();
        sample.month = 0x13;
        assert_eq!(decode(&sample), None);
        sample = raw();
        sample.hour = 0x24;
        assert_eq!(decode(&sample), None);
        sample = raw();
        sample.year = 0x6A; // invalid BCD nibble
        assert_eq!(decode(&sample), None);
        sample = raw();
        sample.second = 0x7A;
        assert_eq!(decode(&sample), None);
    }
}
