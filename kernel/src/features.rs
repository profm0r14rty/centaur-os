//! CPU feature detection and protection-bit bring-up.
//!
//! The raw `CPUID` leaves are collected once and decoded by
//! [`centaur_cpu::CpuFeatures`]. The kernel then enables the protection
//! features that are actually present: `EFER.NXE`, `CR0.WP`, and `CR4` SMEP,
//! SMAP, and UMIP. XSAVE/AVX support is recorded for the Phase 4 context-switch
//! work but OSXSAVE is deliberately left alone in Phase 2.

use centaur_cpu::{CpuFeatures, CpuIdentity, CpuidResult};
use centaur_lock::SpinLock;
use centaur_log::info;

use crate::cpu;

/// Long-mode extended feature enable register.
const EFER: u32 = 0xC000_0080;
/// `EFER.NXE` (no-execute enable).
const EFER_NXE: u64 = 1 << 11;
/// `CR0.WP` (write protect).
const CR0_WP: u64 = 1 << 16;
/// `CR4.UMIP` (user-mode instruction prevention).
const CR4_UMIP: u64 = 1 << 11;
/// `CR4.SMEP` (supervisor-mode execution prevention).
const CR4_SMEP: u64 = 1 << 20;
/// `CR4.SMAP` (supervisor-mode access prevention).
const CR4_SMAP: u64 = 1 << 21;

/// The decoded feature set, published after [`init`].
static FEATURES: SpinLock<CpuFeatures> = SpinLock::new(CpuFeatures::none());

/// Return the feature set detected at boot.
pub fn features() -> CpuFeatures {
    *FEATURES.lock()
}

/// Detect CPU features, enable protection bits, and log a boot summary.
pub fn init() -> CpuFeatures {
    let leaf0 = cpu::cpuid(0, 0);
    let leaf1 = cpu::cpuid(1, 0);
    let max_basic = leaf0.eax;
    let leaf7 = if max_basic >= 7 {
        cpu::cpuid(7, 0)
    } else {
        CpuidResult::default()
    };
    let ext0 = cpu::cpuid(0x8000_0000, 0);
    let max_ext = ext0.eax;
    let ext1 = if max_ext >= 0x8000_0001 {
        cpu::cpuid(0x8000_0001, 0)
    } else {
        CpuidResult::default()
    };
    let ext7 = if max_ext >= 0x8000_0007 {
        cpu::cpuid(0x8000_0007, 0)
    } else {
        CpuidResult::default()
    };

    let identity = CpuIdentity::decode(leaf0, leaf1);
    let features = CpuFeatures::decode(leaf1, leaf7, ext1, ext7);
    *FEATURES.lock() = features;

    info!(target: "cpu", "{}", identity);
    info!(
        target: "cpu",
        "cpuid leaves: basic={:#x} extended={:#x}",
        max_basic,
        max_ext
    );
    info!(
        target: "cpu",
        "features: mwait={} x2apic={} xsave={} avx={} rdrand={} rdseed={} nx={} invtsc={}",
        features.monitor_mwait,
        features.x2apic,
        features.xsave,
        features.avx,
        features.rdrand,
        features.rdseed,
        features.nx,
        features.invariant_tsc,
    );

    let enabled = enable_protections(&features);
    info!(
        target: "cpu",
        "protections: NXE={} WP=true SMEP={} SMAP={} UMIP={}",
        enabled.nx,
        enabled.smep,
        enabled.smap,
        enabled.umip,
    );
    info!(
        target: "cpu",
        "xsave={} avx={} recorded for phase 4 (OSXSAVE untouched)",
        features.xsave,
        features.avx,
    );

    features
}

/// Whether `monitor`/`mwait` are usable for the idle loop.
///
/// CPUID advertises the feature, but firmware can disable it through
/// `IA32_MISC_ENABLE[18]`; both conditions must hold.
pub fn monitor_mwait() -> bool {
    const IA32_MISC_ENABLE: u32 = 0x1A0;
    const MWAIT_DISABLED: u64 = 1 << 18;
    features().monitor_mwait && cpu::rdmsr(IA32_MISC_ENABLE) & MWAIT_DISABLED == 0
}

/// Apply the BSP's protection bits to an application processor.
///
/// `EFER`, `CR0`, and `CR4` are per logical processor. The AP starts with
/// firmware state, so it must mirror the BSP before it runs any kernel code
/// that relies on NX, write-protect, SMEP, SMAP, or UMIP. The feature record was
/// decoded once on the BSP; every CPU is the same model in this kernel.
pub fn init_ap() {
    let features = *FEATURES.lock();
    let _ = enable_protections(&features);
}

/// Which protection bits were actually enabled.
struct Enabled {
    nx: bool,
    smep: bool,
    smap: bool,
    umip: bool,
}

/// Set the protection bits whose CPUID features are present.
fn enable_protections(features: &CpuFeatures) -> Enabled {
    let nx = features.nx;
    if nx {
        let efer = cpu::rdmsr(EFER);
        cpu::wrmsr(EFER, efer | EFER_NXE);
    }

    // CR0.WP exists on every x86-64 CPU; enabling it makes read-only pages
    // read-only for the kernel too.
    let cr0 = cpu::read_cr0();
    cpu::write_cr0(cr0 | CR0_WP);

    let mut cr4 = cpu::read_cr4();
    let smep = features.smep;
    let smap = features.smap;
    let umip = features.umip;
    if smep {
        cr4 |= CR4_SMEP;
    }
    if smap {
        cr4 |= CR4_SMAP;
    }
    if umip {
        cr4 |= CR4_UMIP;
    }
    cpu::write_cr4(cr4);

    Enabled {
        nx,
        smep,
        smap,
        umip,
    }
}
