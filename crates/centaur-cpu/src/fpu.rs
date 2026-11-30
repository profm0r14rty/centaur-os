//! XSAVE/FXSAVE capability decoding.
//!
//! The kernel executes `CPUID` and, once it has enabled the state components in
//! `XCR0`, asks this module for the per-thread area size and the instruction
//! variant to use. Keeping the arithmetic here makes it host-testable: no
//! privileged instruction is executed by this crate.

use crate::cpuid::CpuidResult;

/// Largest XSAVE area this kernel accepts, in bytes.
///
/// A CPU can advertise a very large area when it supports state components the
/// kernel does not enable (AMX, for example). The kernel enables only x87, SSE,
/// and AVX, so a larger answer means the CPUID data is inconsistent with the
/// XCR0 mask and the boot code falls back to FXSAVE.
pub const MAX_AREA_BYTES: usize = 8192;

/// Fixed FXSAVE area size.
pub const FXSAVE_AREA_BYTES: usize = 512;

/// Minimum area for x87 + SSE (the legacy FXSAVE region).
pub const XSAVE_LEGACY_BYTES: usize = 512;

/// Minimum area for x87 + SSE + AVX (legacy region plus the YMM save area).
pub const XSAVE_AVX_BYTES: usize = 576;

/// XCR0 bit 0: x87 state.
pub const XCR0_X87: u64 = 1 << 0;
/// XCR0 bit 1: SSE state.
pub const XCR0_SSE: u64 = 1 << 1;
/// XCR0 bit 2: AVX (YMM) state.
pub const XCR0_AVX: u64 = 1 << 2;

/// Which save/restore instruction pair a CPU needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FpuMode {
    /// No XSAVE: `FXSAVE`/`FXRSTOR` and a 512-byte area.
    Fxsave,
    /// `XSAVE`/`XRSTOR`.
    Xsave,
    /// `XSAVEOPT`/`XRSTOR`.
    Xsaveopt,
    /// `XSAVEC`/`XRSTOR` (compact format).
    Xsavec,
}

/// The FPU state support selected at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FpuSupport {
    /// Save/restore instruction pair.
    pub mode: FpuMode,
    /// The XCR0 value the kernel must program, or zero for FXSAVE.
    pub xcr0: u64,
    /// The per-thread area size in bytes, already rounded to 64.
    pub area_size: usize,
    /// The MXCSR reserved-bit mask from `CPUID.0xD:3`.
    pub mxcsr_mask: u32,
    /// Whether AVX (YMM) state is enabled.
    pub avx: bool,
}

impl FpuSupport {
    /// Decode the mode, XCR0 mask, and MXCSR mask from CPUID.
    ///
    /// `leaf1` is `CPUID.1`, `d0` is `CPUID.0xD:0`, `d1` is `CPUID.0xD:1`, and
    /// `d3` is `CPUID.0xD:3`. The area size is filled by [`Self::with_area`]
    /// after the kernel has programmed XCR0, because `CPUID.0xD:0:EBX` reports
    /// the size for the *currently enabled* components.
    pub fn detect(leaf1: CpuidResult, d0: CpuidResult, d1: CpuidResult, d3: CpuidResult) -> Self {
        let sse = leaf1.edx_bit(25);
        let xsave = leaf1.ecx_bit(26) && sse;
        let avx = leaf1.ecx_bit(28) && d0.eax_bit(2);
        let mxcsr_mask = if d3.eax == 0 { 0xFFFF } else { d3.eax & 0xFFFF };

        if !xsave {
            return Self {
                mode: FpuMode::Fxsave,
                xcr0: 0,
                area_size: FXSAVE_AREA_BYTES,
                mxcsr_mask,
                avx: false,
            };
        }

        let mut xcr0 = XCR0_X87 | XCR0_SSE;
        if avx {
            xcr0 |= XCR0_AVX;
        }
        let mode = if d1.eax_bit(1) {
            FpuMode::Xsavec
        } else if d1.eax_bit(0) {
            FpuMode::Xsaveopt
        } else {
            FpuMode::Xsave
        };
        Self {
            mode,
            xcr0,
            // Filled in by `with_area`; the minimum is always safe until then.
            area_size: if avx {
                XSAVE_AVX_BYTES
            } else {
                XSAVE_LEGACY_BYTES
            },
            mxcsr_mask,
            avx,
        }
    }

    /// Fill the area size from the post-`XSETBV` `CPUID.0xD:0` result.
    ///
    /// Returns `None` when the reported size is smaller than the minimum for the
    /// enabled components, larger than [`MAX_AREA_BYTES`], or larger than the
    /// CPU's advertised maximum (`d0.ecx`, which includes disabled components).
    pub fn with_area(self, d0: CpuidResult) -> Option<Self> {
        if self.mode == FpuMode::Fxsave {
            return Some(self);
        }
        let minimum = if self.avx {
            XSAVE_AVX_BYTES
        } else {
            XSAVE_LEGACY_BYTES
        };
        let reported = d0.ebx as usize;
        let maximum = d0.ecx as usize;
        if reported < minimum || reported > MAX_AREA_BYTES || reported > maximum {
            return None;
        }
        Some(Self {
            area_size: round_up_64(reported),
            ..self
        })
    }

    /// Whether the selected mode uses compact `XSAVEC` format.
    pub const fn compact(self) -> bool {
        matches!(self.mode, FpuMode::Xsavec)
    }

    /// The XSAVE feature mask passed in `EDX:EAX` to the save/restore
    /// instructions, or zero for FXSAVE.
    pub const fn save_mask(self) -> u64 {
        self.xcr0
    }
}

/// Round `value` up to the next multiple of 64.
pub const fn round_up_64(value: usize) -> usize {
    (value + 63) & !63
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(eax: u32, ebx: u32, ecx: u32, edx: u32) -> CpuidResult {
        CpuidResult::new(eax, ebx, ecx, edx)
    }

    #[test]
    fn fxsave_when_xsave_is_absent() {
        // SSE present, XSAVE clear.
        let leaf1 = leaf(0, 0, 0, 1 << 25);
        let support =
            FpuSupport::detect(leaf1, leaf(0, 0, 0, 0), leaf(0, 0, 0, 0), leaf(0, 0, 0, 0));
        assert_eq!(support.mode, FpuMode::Fxsave);
        assert_eq!(support.xcr0, 0);
        assert_eq!(support.area_size, FXSAVE_AREA_BYTES);
        assert!(!support.avx);
    }

    #[test]
    fn xsave_with_x87_and_sse() {
        let leaf1 = leaf(0, 0, 1 << 26, 1 << 25);
        let d0 = leaf(0b11, 576, 1024, 0);
        let support = FpuSupport::detect(leaf1, d0, leaf(0, 0, 0, 0), leaf(0xFFFF, 0, 0, 0));
        assert_eq!(support.mode, FpuMode::Xsave);
        assert_eq!(support.xcr0, XCR0_X87 | XCR0_SSE);
        assert_eq!(support.area_size, XSAVE_LEGACY_BYTES);
        assert_eq!(support.mxcsr_mask, 0xFFFF);
        let sized = support.with_area(leaf(0, 576, 1024, 0)).expect("valid");
        assert_eq!(sized.area_size, 576);
    }

    #[test]
    fn xsavec_and_avx() {
        let leaf1 = leaf(0, 0, (1 << 26) | (1 << 28), 1 << 25);
        let d0 = leaf(0b111, 832, 2048, 0);
        let d1 = leaf(0b11, 0, 0, 0);
        let support = FpuSupport::detect(leaf1, d0, d1, leaf(0xFFFF, 0, 0, 0));
        assert_eq!(support.mode, FpuMode::Xsavec);
        assert_eq!(support.xcr0, 0b111);
        assert!(support.avx);
        assert!(support.compact());
        let sized = support.with_area(leaf(0, 832, 2048, 0)).expect("valid");
        assert_eq!(sized.area_size, round_up_64(832));
    }

    #[test]
    fn xsaveopt_is_chosen_when_xsavec_is_absent() {
        let leaf1 = leaf(0, 0, 1 << 26, 1 << 25);
        let support = FpuSupport::detect(
            leaf1,
            leaf(0b11, 576, 1024, 0),
            leaf(1, 0, 0, 0),
            leaf(0xFFFF, 0, 0, 0),
        );
        assert_eq!(support.mode, FpuMode::Xsaveopt);
    }

    #[test]
    fn avx_is_ignored_when_the_ymm_bit_is_missing() {
        let leaf1 = leaf(0, 0, (1 << 26) | (1 << 28), 1 << 25);
        let d0 = leaf(0b011, 576, 1024, 0);
        let support = FpuSupport::detect(leaf1, d0, leaf(0, 0, 0, 0), leaf(0xFFFF, 0, 0, 0));
        assert!(!support.avx);
        assert_eq!(support.xcr0, XCR0_X87 | XCR0_SSE);
    }

    #[test]
    fn oversized_or_inconsistent_area_is_rejected() {
        let leaf1 = leaf(0, 0, 1 << 26, 1 << 25);
        let support = FpuSupport::detect(
            leaf1,
            leaf(0b11, 576, 1024, 0),
            leaf(0, 0, 0, 0),
            leaf(0xFFFF, 0, 0, 0),
        );
        assert!(support
            .with_area(leaf(0, (MAX_AREA_BYTES + 64) as u32, 65536, 0))
            .is_none());
        assert!(support.with_area(leaf(0, 16, 1024, 0)).is_none());
        assert!(support.with_area(leaf(0, 2048, 1024, 0)).is_none());
    }

    #[test]
    fn area_is_rounded_to_a_cache_line() {
        assert_eq!(round_up_64(512), 512);
        assert_eq!(round_up_64(576), 576);
        assert_eq!(round_up_64(577), 640);
        assert_eq!(round_up_64(832), 832);
    }

    #[test]
    fn zero_mxcsr_mask_uses_the_documented_default() {
        let leaf1 = leaf(0, 0, 1 << 26, 1 << 25);
        let support = FpuSupport::detect(
            leaf1,
            leaf(0b11, 512, 1024, 0),
            leaf(0, 0, 0, 0),
            leaf(0, 0, 0, 0),
        );
        assert_eq!(support.mxcsr_mask, 0xFFFF);
    }
}
