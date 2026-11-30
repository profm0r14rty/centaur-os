//! `qtest-r4` fault hook for the multithreaded unmap-while-hammering test.
//!
//! A correct targeted TLB shootdown makes a hammer thread take a user `#PF`.
//! Normal user faults kill the whole process; the test needs the fault to retire
//! only that thread so the main thread can report `stale=0`. The hook is
//! compiled only into `qtest-r4` kernels and only matches the registered probe
//! address.

use core::sync::atomic::{AtomicU64, Ordering};

static PROBE: AtomicU64 = AtomicU64::new(0);

/// Register the probe address from userland (`INFO_TLB_PROBE`).
pub fn set_probe(address: u64) {
    PROBE.store(address, Ordering::Release);
}

/// Whether `address` is the registered probe page.
pub fn is_probe(address: u64) -> bool {
    let probe = PROBE.load(Ordering::Acquire);
    probe != 0 && (address & !0xFFF) == probe
}

/// Report the expected fault and retire only the faulting thread.
pub fn fault() -> ! {
    crate::kprintln!("QTEST: r4smp tlb fault");
    crate::sched::exit_current()
}
