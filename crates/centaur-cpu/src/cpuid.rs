//! CPUID result decoding and feature detection.
//!
//! The kernel executes `CPUID` and hands the raw leaves to this module. Keeping
//! bit decoding here means the whole feature policy is unit-tested on the host
//! with synthetic leaves.

use core::fmt;

/// The four 32-bit registers returned by `CPUID`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuidResult {
    /// `EAX` result.
    pub eax: u32,
    /// `EBX` result.
    pub ebx: u32,
    /// `ECX` result.
    pub ecx: u32,
    /// `EDX` result.
    pub edx: u32,
}

impl CpuidResult {
    /// Construct a result from its four registers.
    pub const fn new(eax: u32, ebx: u32, ecx: u32, edx: u32) -> Self {
        Self { eax, ebx, ecx, edx }
    }

    /// Return bit `index` of `EAX`.
    pub const fn eax_bit(self, index: u32) -> bool {
        self.eax & (1 << index) != 0
    }

    /// Return bit `index` of `EBX`.
    pub const fn ebx_bit(self, index: u32) -> bool {
        self.ebx & (1 << index) != 0
    }

    /// Return bit `index` of `ECX`.
    pub const fn ecx_bit(self, index: u32) -> bool {
        self.ecx & (1 << index) != 0
    }

    /// Return bit `index` of `EDX`.
    pub const fn edx_bit(self, index: u32) -> bool {
        self.edx & (1 << index) != 0
    }

    /// Decode the 12-byte vendor string from leaf 0.
    pub const fn vendor_bytes(self) -> [u8; 12] {
        let [a, b, c, d] = self.ebx.to_le_bytes();
        let [e, f, g, h] = self.edx.to_le_bytes();
        let [i, j, k, l] = self.ecx.to_le_bytes();
        [a, b, c, d, e, f, g, h, i, j, k, l]
    }

    /// Return the vendor string, or `"unknown"` when it is not printable.
    pub fn vendor(self) -> &'static str {
        let bytes = self.vendor_bytes();
        match &bytes {
            b"GenuineIntel" => "GenuineIntel",
            b"AuthenticAMD" => "AuthenticAMD",
            b"CentaurHauls" => "CentaurHauls",
            _ => "unknown",
        }
    }
}

/// Decoded processor identity from CPUID leaves 0 and 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuIdentity {
    /// Vendor string.
    pub vendor: &'static str,
    /// Base family, with the extended-family arithmetic applied.
    pub family: u32,
    /// Model, with the extended-model arithmetic applied.
    pub model: u32,
    /// Stepping id.
    pub stepping: u32,
}

impl CpuIdentity {
    /// Decode identity from CPUID leaf 0 and leaf 1.
    pub fn decode(leaf0: CpuidResult, leaf1: CpuidResult) -> Self {
        let base_family = (leaf1.eax >> 8) & 0xF;
        let base_model = (leaf1.eax >> 4) & 0xF;
        let ext_family = (leaf1.eax >> 20) & 0xFF;
        let ext_model = (leaf1.eax >> 16) & 0xF;
        let family = if base_family == 0xF {
            base_family + ext_family
        } else {
            base_family
        };
        let model = if base_family == 0x6 || base_family == 0xF {
            base_model | (ext_model << 4)
        } else {
            base_model
        };
        Self {
            vendor: leaf0.vendor(),
            family,
            model,
            stepping: leaf1.eax & 0xF,
        }
    }
}

impl fmt::Display for CpuIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} family {:#x} model {:#x} stepping {}",
            self.vendor, self.family, self.model, self.stepping
        )
    }
}

/// Features this kernel cares about, decoded from CPUID.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuFeatures {
    /// `CPUID.1:ECX[3]` — MONITOR/MWAIT is available.
    pub monitor_mwait: bool,
    /// `CPUID.1:ECX[21]` — x2APIC is available.
    pub x2apic: bool,
    /// `CPUID.1:ECX[24]` — the local APIC supports TSC-deadline mode.
    pub tsc_deadline: bool,
    /// `CPUID.1:ECX[26]` — XSAVE is available.
    pub xsave: bool,
    /// `CPUID.1:ECX[27]` — the OS has enabled XSAVE (CR4.OSXSAVE).
    pub osxsave: bool,
    /// `CPUID.1:ECX[28]` — AVX is available.
    pub avx: bool,
    /// `CPUID.1:ECX[30]` — RDRAND is available.
    pub rdrand: bool,
    /// `CPUID.7.0:EBX[7]` — SMEP is available.
    pub smep: bool,
    /// `CPUID.7.0:EBX[18]` — RDSEED is available.
    pub rdseed: bool,
    /// `CPUID.7.0:EBX[20]` — SMAP is available.
    pub smap: bool,
    /// `CPUID.7.0:ECX[2]` — UMIP is available.
    pub umip: bool,
    /// `CPUID.0x80000001:EDX[20]` — the NX (no-execute) bit is available.
    pub nx: bool,
    /// `CPUID.0x80000007:EDX[8]` — the TSC is invariant.
    pub invariant_tsc: bool,
    /// `CPUID.7.0:EBX[3]` — the 1 GiB page bit is available (recorded, not used yet).
    pub gb_pages: bool,
}

impl CpuFeatures {
    /// A feature set with every bit clear, usable in a `static`.
    pub const fn none() -> Self {
        Self {
            monitor_mwait: false,
            x2apic: false,
            tsc_deadline: false,
            xsave: false,
            osxsave: false,
            avx: false,
            rdrand: false,
            smep: false,
            rdseed: false,
            smap: false,
            umip: false,
            nx: false,
            invariant_tsc: false,
            gb_pages: false,
        }
    }

    /// Decode the feature set from the leaves the kernel collects.
    pub const fn decode(
        leaf1: CpuidResult,
        leaf7: CpuidResult,
        ext1: CpuidResult,
        ext7: CpuidResult,
    ) -> Self {
        Self {
            monitor_mwait: leaf1.ecx_bit(3),
            x2apic: leaf1.ecx_bit(21),
            tsc_deadline: leaf1.ecx_bit(24),
            xsave: leaf1.ecx_bit(26),
            osxsave: leaf1.ecx_bit(27),
            avx: leaf1.ecx_bit(28),
            rdrand: leaf1.ecx_bit(30),
            smep: leaf7.ebx_bit(7),
            rdseed: leaf7.ebx_bit(18),
            smap: leaf7.ebx_bit(20),
            umip: leaf7.ecx_bit(2),
            nx: ext1.edx_bit(20),
            invariant_tsc: ext7.edx_bit(8),
            gb_pages: leaf7.ebx_bit(3),
        }
    }

    /// A compact comma-separated list for the boot log.
    pub fn summary(&self, out: &mut impl fmt::Write) -> fmt::Result {
        let mut first = true;
        macro_rules! item {
            ($name:literal, $value:expr) => {
                if $value {
                    if !first {
                        out.write_str(",")?;
                    }
                    out.write_str($name)?;
                    first = false;
                }
            };
        }
        item!("x2apic", self.x2apic);
        item!("xsave", self.xsave);
        item!("osxsave", self.osxsave);
        item!("avx", self.avx);
        item!("rdrand", self.rdrand);
        item!("rdseed", self.rdseed);
        item!("smep", self.smep);
        item!("smap", self.smap);
        item!("umip", self.umip);
        item!("nx", self.nx);
        item!("invtsc", self.invariant_tsc);
        item!("tsc-deadline", self.tsc_deadline);
        item!("gbpages", self.gb_pages);
        if first {
            out.write_str("none")?;
        }
        Ok(())
    }
}

/// Where a TSC frequency estimate came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TscSource {
    /// `CPUID.0x15` crystal-clock arithmetic.
    Cpuid15,
    /// A calibration loop against the HPET or PIT.
    Calibration,
    /// `CPUID.0x16` base frequency (a last-resort approximation).
    Cpuid16,
}

impl TscSource {
    /// A short label for the boot log.
    pub const fn as_str(self) -> &'static str {
        match self {
            TscSource::Cpuid15 => "cpuid-0x15",
            TscSource::Calibration => "calibration",
            TscSource::Cpuid16 => "cpuid-0x16",
        }
    }
}

/// A TSC frequency estimate and its provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TscFrequency {
    /// Estimated TSC frequency in hertz. Zero when unknown.
    pub hz: u64,
    /// Where the estimate came from.
    pub source: TscSource,
}

/// Decode `CPUID.0x15` into a TSC frequency.
///
/// `ECX` is the core crystal clock in hertz, `EBX` the TSC/crystal ratio
/// numerator, and `EAX` the denominator. Any zero means the leaf does not
/// describe the TSC, which is common in virtual machines.
pub const fn tsc_hz_from_leaf15(leaf: CpuidResult) -> Option<u64> {
    if leaf.eax == 0 || leaf.ebx == 0 || leaf.ecx == 0 {
        return None;
    }
    Some((leaf.ecx as u64) * (leaf.ebx as u64) / (leaf.eax as u64))
}

/// Decode `CPUID.0x16` base frequency in MHz.
///
/// This is the nominal processor frequency, not necessarily the TSC rate, so it
/// is only used when nothing better exists.
pub const fn tsc_hz_from_leaf16(leaf: CpuidResult) -> Option<u64> {
    if leaf.eax == 0 {
        return None;
    }
    Some(leaf.eax as u64 * 1_000_000)
}

/// A selected TSC frequency and whether CPUID disagreed with the measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TscSelection {
    /// The frequency the kernel should use.
    pub frequency: TscFrequency,
    /// `true` when a non-invariant CPU reported a CPUID frequency that the
    /// calibration window contradicted and the measurement won.
    pub disputed: bool,
}

/// Choose the TSC frequency from CPUID and/or a calibration measurement.
///
/// An invariant TSC (`CPUID.0x80000007:EDX[8]`) runs at a constant rate, so a
/// CPUID-derived frequency is trusted directly: it cannot have been skewed by
/// frequency scaling or a descheduled vCPU. Without that guarantee the CPUID
/// value is cross-checked against `measured_hz` within a factor of four, which
/// catches hypervisors that report a nominal crystal value unrelated to the
/// emulated TSC.
pub fn select_tsc_frequency(
    leaf15: CpuidResult,
    leaf16: CpuidResult,
    measured_hz: Option<u64>,
    invariant: bool,
) -> Option<TscSelection> {
    let leaf15_hz = match tsc_hz_from_leaf15(leaf15) {
        Some(hz) if hz > 0 => Some(hz),
        _ => None,
    };
    let leaf16_hz = tsc_hz_from_leaf16(leaf16);

    if invariant {
        if let Some(hz) = leaf15_hz {
            return Some(selection(hz, TscSource::Cpuid15, false));
        }
        if let Some(hz) = leaf16_hz {
            return Some(selection(hz, TscSource::Cpuid16, false));
        }
    }

    if let Some(hz) = leaf15_hz {
        match measured_hz {
            Some(measured)
                if hz.saturating_mul(4) >= measured && measured.saturating_mul(4) >= hz =>
            {
                return Some(selection(hz, TscSource::Cpuid15, false));
            }
            Some(measured) => {
                return Some(selection(measured, TscSource::Calibration, true));
            }
            None => return Some(selection(hz, TscSource::Cpuid15, false)),
        }
    }

    if let Some(measured) = measured_hz {
        return Some(selection(measured, TscSource::Calibration, false));
    }
    leaf16_hz.map(|hz| selection(hz, TscSource::Cpuid16, false))
}

const fn selection(hz: u64, source: TscSource, disputed: bool) -> TscSelection {
    TscSelection {
        frequency: TscFrequency { hz, source },
        disputed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(eax: u32, ebx: u32, ecx: u32, edx: u32) -> CpuidResult {
        CpuidResult::new(eax, ebx, ecx, edx)
    }

    #[test]
    fn vendor_strings_are_decoded_from_leaf_zero() {
        let intel = leaf(0, 0x756E_6547, 0x6C65_746E, 0x4965_6E69); // "GenuineIntel"
        assert_eq!(intel.vendor(), "GenuineIntel");
        let amd = leaf(0, 0x6874_7541, 0x444D_4163, 0x6974_6E65); // "AuthenticAMD"
        assert_eq!(amd.vendor(), "AuthenticAMD");
        assert_eq!(leaf(0, 0, 0, 0).vendor(), "unknown");
    }

    #[test]
    fn identity_applies_extended_family_and_model() {
        // Family 0xF, extended family 0x0A => family 0x19; model 0x1 + ext 0x2.
        let leaf1 = leaf(0x00A2_0F11, 0, 0, 0);
        let identity = CpuIdentity::decode(leaf(0, 0x756E_6547, 0x6C65_746E, 0x4965_6E69), leaf1);
        assert_eq!(identity.family, 0x19);
        assert_eq!(identity.model, 0x21);
        assert_eq!(identity.stepping, 1);
        assert_eq!(identity.vendor, "GenuineIntel");
    }

    #[test]
    fn feature_bits_are_extracted_from_the_right_leaves() {
        let leaf1 = leaf(
            0,
            0,
            (1 << 21) | (1 << 24) | (1 << 26) | (1 << 28) | (1 << 30),
            0,
        );
        let leaf7 = leaf(0, (1 << 7) | (1 << 18) | (1 << 20) | (1 << 3), 1 << 2, 0);
        let ext1 = leaf(0, 0, 0, 1 << 20);
        let ext7 = leaf(0, 0, 0, 1 << 8);
        let features = CpuFeatures::decode(leaf1, leaf7, ext1, ext7);
        assert!(features.x2apic);
        assert!(features.tsc_deadline);
        assert!(features.xsave);
        assert!(!features.osxsave);
        assert!(features.avx);
        assert!(features.rdrand);
        assert!(features.rdseed);
        assert!(features.smep);
        assert!(features.smap);
        assert!(features.umip);
        assert!(features.nx);
        assert!(features.invariant_tsc);
        assert!(features.gb_pages);
        assert_eq!(features, CpuFeatures::decode(leaf1, leaf7, ext1, ext7));
    }

    #[test]
    fn feature_summary_is_stable() {
        struct Buffer {
            text: [u8; 128],
            len: usize,
        }
        impl fmt::Write for Buffer {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                let end = self.len + s.len();
                if end > self.text.len() {
                    return Err(fmt::Error);
                }
                self.text[self.len..end].copy_from_slice(s.as_bytes());
                self.len = end;
                Ok(())
            }
        }
        let mut buffer = Buffer {
            text: [0; 128],
            len: 0,
        };
        CpuFeatures::default()
            .summary(&mut buffer)
            .expect("buffer is large enough");
        assert_eq!(
            core::str::from_utf8(&buffer.text[..buffer.len]).expect("valid UTF-8"),
            "none"
        );
    }

    #[test]
    fn tsc_leaf15_requires_all_three_fields() {
        assert_eq!(tsc_hz_from_leaf15(leaf(0, 0, 0, 0)), None);
        assert_eq!(tsc_hz_from_leaf15(leaf(0, 100, 25_000_000, 0)), None);
        // 25 MHz crystal * 400 / 8 = 1.25 GHz.
        assert_eq!(
            tsc_hz_from_leaf15(leaf(8, 400, 25_000_000, 0)),
            Some(1_250_000_000)
        );
    }

    #[test]
    fn tsc_leaf16_uses_base_mhz() {
        assert_eq!(tsc_hz_from_leaf16(leaf(0, 0, 0, 0)), None);
        assert_eq!(
            tsc_hz_from_leaf16(leaf(2_400, 3_000, 100, 0)),
            Some(2_400_000_000)
        );
    }

    #[test]
    fn invariant_tsc_trusts_cpuid_over_a_disagreeing_measurement() {
        let leaf15 = leaf(8, 400, 25_000_000, 0); // 1.25 GHz
        let selected = select_tsc_frequency(leaf15, leaf(0, 0, 0, 0), Some(3_000_000_000), true)
            .expect("CPUID 0x15 is usable");
        assert_eq!(selected.frequency.hz, 1_250_000_000);
        assert_eq!(selected.frequency.source, TscSource::Cpuid15);
        assert!(!selected.disputed);
    }

    #[test]
    fn invariant_tsc_falls_back_to_leaf16_then_measurement() {
        let selected = select_tsc_frequency(leaf(0, 0, 0, 0), leaf(2_000, 0, 0, 0), Some(1), true)
            .expect("leaf 0x16");
        assert_eq!(selected.frequency.source, TscSource::Cpuid16);
        assert_eq!(selected.frequency.hz, 2_000_000_000);

        let selected = select_tsc_frequency(
            leaf(0, 0, 0, 0),
            leaf(0, 0, 0, 0),
            Some(1_500_000_000),
            true,
        )
        .expect("measurement");
        assert_eq!(selected.frequency.source, TscSource::Calibration);
    }

    #[test]
    fn non_invariant_cpuid_is_cross_checked() {
        let leaf15 = leaf(8, 400, 25_000_000, 0); // 1.25 GHz
        let agreeing = select_tsc_frequency(leaf15, leaf(0, 0, 0, 0), Some(1_300_000_000), false)
            .expect("agrees");
        assert_eq!(agreeing.frequency.source, TscSource::Cpuid15);
        assert!(!agreeing.disputed);

        let disputed = select_tsc_frequency(leaf15, leaf(0, 0, 0, 0), Some(8_000_000_000), false)
            .expect("measurement wins");
        assert_eq!(disputed.frequency.source, TscSource::Calibration);
        assert_eq!(disputed.frequency.hz, 8_000_000_000);
        assert!(disputed.disputed);
    }

    #[test]
    fn selection_without_any_source_is_none() {
        assert_eq!(
            select_tsc_frequency(leaf(0, 0, 0, 0), leaf(0, 0, 0, 0), None, true),
            None
        );
    }
}
