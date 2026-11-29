//! In-kernel microbenchmarks used by `xtask bench`.
//!
//! These measurements need privileged state that userland cannot reach: the
//! page-fault handler operates on a fresh address space, and the tracing
//! overhead probe must compile the exact disabled-path loop. The rest of the
//! benchmark suite (syscalls, context switches, rings, CFS I/O) runs in the
//! `bench` userland tool.

#[cfg(feature = "qtest-bench")]
use centaur_mm::paging::Permissions;
#[cfg(feature = "qtest-bench")]
use centaur_mm::{VirtAddr, PAGE_SIZE};

#[cfg(feature = "qtest-bench")]
use crate::timer;

/// Number of demand-zero faults measured.
#[cfg(feature = "qtest-bench")]
const FAULTS: u64 = 4096;
/// Probe iterations for the tracing overhead measurement.
#[cfg(feature = "qtest-bench")]
const TRACE_ITERATIONS: u64 = 1_000_000;

/// Run the privileged benchmarks and print `BENCH:` markers.
#[cfg(feature = "qtest-bench")]
pub fn run() {
    let cycles = page_fault_cycles();
    let hz = timer::tsc_hz().max(1);
    let ns = cycles.saturating_mul(1_000_000_000) / hz;
    crate::kprintln!("BENCH: page_fault_ns={}", ns / FAULTS);

    let disabled = crate::hoofprint::disabled_probe(TRACE_ITERATIONS);
    let enabled = crate::hoofprint::enabled_probe(TRACE_ITERATIONS);
    crate::kprintln!(
        "BENCH: trace_disabled_cycles_per_call={}",
        disabled / TRACE_ITERATIONS
    );
    crate::kprintln!(
        "BENCH: trace_enabled_cycles_per_call={}",
        enabled / TRACE_ITERATIONS
    );
    crate::kprintln!("BENCH: done");
    crate::cpu::isa_debug_exit(crate::cpu::QTEST_BENCH);
}

/// Time `FAULTS` demand-zero page faults in a throwaway user address space.
#[cfg(feature = "qtest-bench")]
fn page_fault_cycles() -> u64 {
    use crate::mm::address_space::AddressSpace;

    let Some(mut space) = AddressSpace::new_user() else {
        return 0;
    };
    let base = 0x2000_0000u64;
    let length = FAULTS * PAGE_SIZE;
    let Some(start) = VirtAddr::try_new(base) else {
        return 0;
    };
    if space
        .map_anon(start, length, Permissions::user_read_write())
        .is_err()
    {
        return 0;
    }
    let start_tsc = crate::cpu::rdtsc();
    for page in 0..FAULTS {
        // Every address is in the demand-zero VMA but has no PTE yet.
        let _ = space.handle_fault(base + page * PAGE_SIZE, true);
    }
    let elapsed = crate::cpu::rdtsc().wrapping_sub(start_tsc);
    // Drop the address space; this frees the frames the faults allocated.
    space.destroy();
    elapsed
}
