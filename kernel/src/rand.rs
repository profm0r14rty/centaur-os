//! Kernel CSPRNG seeding and access.
//!
//! The generator itself lives in [`centaur_rand`] and is verified against the
//! RFC 8439 vectors on the host. This module gathers a 256-bit seed from
//! `RDSEED`/`RDRAND` when CPUID advertises them, mixes in TSC jitter on every
//! word, and falls back to a SplitMix64-stirred TSC/stack/counter value when
//! neither instruction is available.
//!
//! Early-boot entropy is inherently limited: before devices are running, the
//! only timing source is the TSC. The generator rekeys after every 32 bytes of
//! output (fast key erasure), and the seed is mixed with hardware randomness
//! whenever the CPU provides it.

use centaur_cpu::CpuFeatures;
use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};
use centaur_rand::Rng;

use crate::cpu;

/// The global generator. Interrupts are disabled while it is borrowed because
/// a future interrupt handler may also consume randomness.
static RNG: IrqSpinLock<Option<Rng>> = IrqSpinLock::new(None);

/// Seed the generator and publish it.
pub fn init(features: &CpuFeatures) {
    let (seed, source) = gather_seed(features);
    let mut guard = RNG.lock();
    *guard = Some(Rng::from_seed(seed));
    info!(target: "rng", "ChaCha20 CSPRNG seeded from {}", source);
}

/// Fill `out` with random bytes. Returns `false` if the generator was not
/// initialised (the buffer is zeroed in that case).
pub fn fill_bytes(out: &mut [u8]) -> bool {
    match RNG.lock().as_mut() {
        Some(rng) => {
            rng.fill_bytes(out);
            true
        }
        None => {
            warn!(target: "rng", "randomness requested before seeding");
            out.fill(0);
            false
        }
    }
}

/// Return one random 64-bit word, or zero before seeding.
pub fn next_u64() -> u64 {
    let mut bytes = [0u8; 8];
    fill_bytes(&mut bytes);
    u64::from_le_bytes(bytes)
}

/// Generate two buffers and check that the generator advances.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let mut first = [0u8; 32];
    let mut second = [0u8; 32];
    if !fill_bytes(&mut first) || !fill_bytes(&mut second) {
        return false;
    }
    first != second && first.iter().any(|byte| *byte != 0)
}

/// Gather 32 seed bytes and describe their source.
fn gather_seed(features: &CpuFeatures) -> ([u8; 32], &'static str) {
    let mut seed = [0u8; 32];
    let mut state = cpu::rdtsc()
        ^ (cpu::read_rsp() << 1)
        ^ (cpu::read_rbp().rotate_left(7))
        ^ 0x9E37_79B9_7F4A_7C15;
    let mut source = "tsc-jitter";
    let mut hardware = false;

    for chunk in seed.chunks_mut(8) {
        let mut value = None;
        if features.rdseed {
            value = retry(cpu::rdseed64);
            if value.is_some() {
                source = "rdseed+tsc-jitter";
                hardware = true;
            }
        }
        if value.is_none() && features.rdrand {
            value = retry(cpu::rdrand64);
            if value.is_some() {
                source = "rdrand+tsc-jitter";
                hardware = true;
            }
        }
        let base = value.unwrap_or_else(|| splitmix64(&mut state));
        let timing = cpu::rdtsc().rotate_left(17) ^ splitmix64(&mut state);
        let word = base ^ timing;
        chunk.copy_from_slice(&word.to_le_bytes());
    }

    if !hardware && features.rdrand {
        // The instructions exist but every attempt failed; the TSC path is
        // still used and the log says so.
        source = "tsc-jitter (rdrand failed)";
    }
    (seed, source)
}

/// Retry a non-deterministic CPU instruction up to 16 times.
fn retry(read: fn() -> Option<u64>) -> Option<u64> {
    for _ in 0..16 {
        if let Some(value) = read() {
            return Some(value);
        }
    }
    None
}

/// SplitMix64 step used to stir timing entropy.
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}
