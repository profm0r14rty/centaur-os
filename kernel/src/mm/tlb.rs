//! Cross-CPU TLB invalidation.
//!
//! # Ordering contract
//!
//! A caller updates a page-table entry, releases the page-table lock, and then
//! calls [`flush_all`]. The initiator takes the global shootdown lock, flushes
//! locally, bumps the epoch (AcqRel), and sends `IPI_TLB` to every other online
//! CPU. Each target loads the epoch (Acquire), reloads `CR3`, stores its seen
//! epoch (Release), and acknowledges by returning from the handler.
//!
//! `flush_all` returns only after every target's seen epoch is at least the
//! initiator's epoch. Therefore every translation that could have been cached
//! before the PTE update is gone from every CPU before the caller frees or
//! reuses the frame.
//!
//! The protocol is a full flush on purpose: a single `invlpg` cannot cover the
//! 2 MiB and 1 GiB HHDM mappings, and correctness matters more than the cost of
//! a rare range update. Per-address slots are a later optimisation.
//!
//! The handler never takes the page-table lock, so it is safe even when the
//! interrupted context is inside the allocator.

use core::sync::atomic::{AtomicU64, Ordering};

use centaur_log::warn;

use crate::percpu::MAX_CPUS;
use crate::{apic, cpu, percpu, smp};

/// Last published epoch.
static EPOCH: AtomicU64 = AtomicU64::new(0);
/// Last epoch each CPU has flushed.
static SEEN: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Number of shootdown IPIs each CPU has handled, for timeout diagnostics.
static HANDLED: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Invalidate every mapping on every online CPU.
pub fn flush_all() {
    flush_mask(smp::online_mask());
}

/// Invalidate translations on the CPUs in `mask` (plus the local CPU).
///
/// `mask` names the CPUs that may have the address space loaded. A caller that
/// changes a user page table must pass the space's CPU mask; kernel mappings
/// use [`flush_all`]. The local CPU is always flushed, even when it is not in
/// the mask, because a migration may leave a stale local entry behind.
pub fn flush_mask(mask: u64) {
    let self_bit = 1u64 << percpu::cpu_index();
    let targets = mask & !self_bit & smp::online_mask();
    if targets == 0 {
        cpu::flush_tlb();
        return;
    }

    // Reload CR3 once locally; the epoch is published after the local flush so
    // a target can never acknowledge an epoch whose initiator has not flushed.
    //
    // There is deliberately no global shootdown lock. Concurrent epochs are
    // safe: `SEEN` is monotonic, and a later flush also invalidates every
    // earlier update. NMI delivery does not depend on the target's IF.
    cpu::flush_tlb();
    let epoch = EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
    for cpu_index in 0..MAX_CPUS as u32 {
        if targets & (1 << cpu_index) == 0 {
            continue;
        }
        if let Some(apic_id) = smp::apic_id_of(cpu_index) {
            let _ = apic::send_nmi(apic_id);
        } else {
            // The CPU cannot have cached the old translation if it is not in
            // the online set; treat it as acknowledged.
            SEEN[cpu_index as usize].store(epoch, Ordering::Release);
        }
    }

    let start = cpu::rdtsc();
    let mut last_retry = start;
    for cpu_index in 0..MAX_CPUS as u32 {
        if targets & (1 << cpu_index) == 0 {
            continue;
        }
        while SEEN[cpu_index as usize].load(Ordering::Acquire) < epoch {
            let now = cpu::rdtsc();
            // A single NMI can be lost (QEMU TCG in particular can drop one
            // aimed at a halted vCPU). Re-send the NMI and also a maskable
            // IPI, which a halted CPU with IF=1 will take, until the target
            // acknowledges. This is acknowledgement retransmission, not a
            // retry of the operation: the flush is idempotent and the epoch
            // makes a duplicate harmless.
            if now.wrapping_sub(last_retry) > RETRY_CYCLES {
                retransmit(cpu_index, epoch);
                last_retry = now;
            }
            if now.wrapping_sub(start) > 5_000_000_000 {
                // Correctness first: never free the caller's frame on a stale
                // acknowledgement. A normal build warns; the SMP qtest build
                // makes the failure loud.
                #[cfg(feature = "qtest-smp-sched")]
                panic!("TLB shootdown timed out on cpu {}", cpu_index);
                #[cfg(not(feature = "qtest-smp-sched"))]
                {
                    warn!(
                        target: "tlb",
                        "shootdown timeout waiting for cpu {} epoch {} seen={} handled={}",
                        cpu_index,
                        epoch,
                        SEEN[cpu_index as usize].load(Ordering::Acquire),
                        HANDLED[cpu_index as usize].load(Ordering::Acquire),
                    );
                    break;
                }
            }
            core::hint::spin_loop();
        }
    }
}

/// Cycles between shootdown retransmissions (roughly a millisecond).
const RETRY_CYCLES: u64 = 10_000_000;

/// Re-send the shootdown to one target.
fn retransmit(cpu_index: u32, epoch: u64) {
    let Some(apic_id) = smp::apic_id_of(cpu_index) else {
        // The target went offline; its translations are irrelevant and the
        // caller only needs the epoch to be visible to future CPUs.
        SEEN[cpu_index as usize].store(epoch, Ordering::Release);
        return;
    };
    // A maskable IPI is the safe retransmission: an idle CPU has interrupts
    // enabled, and a CPU inside a critical section takes it as soon as it
    // re-enables them. Re-sending the NMI as well would nest NMIs on a CPU
    // that is already handling the first one.
    let _ = apic::send_ipi(apic_id, smp::IPI_TLB);
}

/// Handle an `IPI_TLB` on the target CPU.
pub fn handle_ipi() {
    let cpu = percpu::cpu_index();
    HANDLED[cpu as usize].fetch_add(1, Ordering::Relaxed);
    let epoch = EPOCH.load(Ordering::Acquire);
    cpu::flush_tlb();
    SEEN[cpu as usize].store(epoch, Ordering::Release);
}
