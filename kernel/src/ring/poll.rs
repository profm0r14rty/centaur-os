//! Submission-queue poll threads.
//!
//! A ring may ask for a kernel thread that owns its submission queue, so the
//! producer only writes an SQE and rings a doorbell instead of entering the
//! kernel. The thread is gated by a `KIND_RINGPOLL` capability, spends its time
//! spinning, then yielding, then sleeping after an idle timeout, and exits when
//! the ring goes away.
//!
//! Exactly one context may advance `sq_head`. While the poll thread is running,
//! `ring_enter` refuses `to_submit != 0`; the poll thread is the only consumer.

use alloc::sync::{Arc, Weak};
use core::sync::atomic::AtomicU8;
use core::sync::atomic::{AtomicU32, Ordering};

use centaur_abi::Error;
use centaur_lock::IrqSpinLock;

use super::{Ring, MAX_SQPOLL_RINGS, POLL_RUNNING, POLL_STOPPING};
use crate::{sched, timer};

/// Spins before yielding.
const SPIN_ROUNDS: u32 = 64;
/// Yields before sleeping.
const YIELD_ROUNDS: u32 = 64;
/// How long the sleeping thread waits before re-checking the ring, in ticks.
const IDLE_WAKE_TICKS: u64 = 10;
/// SQEs admitted per pass, so one ring cannot monopolise a CPU.
const BATCH: u32 = 32;

/// One slot per poll thread. The thread reads its own slot.
static SLOTS: [IrqSpinLock<Option<Weak<Ring>>>; MAX_SQPOLL_RINGS as usize] =
    [const { IrqSpinLock::new(None) }; MAX_SQPOLL_RINGS as usize];
/// Next slot to hand out.
static NEXT_SLOT: AtomicU32 = AtomicU32::new(0);
/// Number of rings that have asked for a poll thread.
static LIVE: AtomicU8 = AtomicU8::new(0);

/// Start a poll thread for `ring`.
pub(crate) fn spawn(ring: &Arc<Ring>) -> Result<(), Error> {
    let slot = NEXT_SLOT.fetch_add(1, Ordering::AcqRel);
    if slot >= MAX_SQPOLL_RINGS {
        NEXT_SLOT.fetch_sub(1, Ordering::AcqRel);
        return Err(Error::Enomem);
    }
    LIVE.fetch_add(1, Ordering::AcqRel);
    *SLOTS[slot as usize].lock() = Some(Arc::downgrade(ring));
    ring.poll.store(super::POLL_STARTING, Ordering::Release);
    let entry: extern "C" fn() -> ! = match slot {
        0 => poll_zero,
        1 => poll_one,
        2 => poll_two,
        3 => poll_three,
        4 => poll_four,
        5 => poll_five,
        6 => poll_six,
        _ => poll_seven,
    };
    if sched::spawn_kernel("ring-poll", entry).is_none() {
        *SLOTS[slot as usize].lock() = None;
        LIVE.fetch_sub(1, Ordering::AcqRel);
        ring.poll.store(super::POLL_OFF, Ordering::Release);
        return Err(Error::Enomem);
    }
    Ok(())
}

/// Number of live poll threads, for diagnostics and tests.
#[cfg(feature = "selftest")]
pub fn live() -> u32 {
    u32::from(LIVE.load(Ordering::Acquire))
}

/// The poll loop for one slot.
fn run(slot: u32) -> ! {
    let mut idle = 0u32;
    loop {
        let Some(ring) = SLOTS[slot as usize]
            .lock()
            .as_ref()
            .and_then(|weak| weak.upgrade())
        else {
            LIVE.fetch_sub(1, Ordering::AcqRel);
            sched::exit_current();
        };
        if ring.poll_state() == POLL_STOPPING {
            *SLOTS[slot as usize].lock() = None;
            ring.poll.store(super::POLL_OFF, Ordering::Release);
            ring.set_header_poll_flag(false);
            LIVE.fetch_sub(1, Ordering::AcqRel);
            sched::exit_current();
        }
        ring.poll.store(POLL_RUNNING, Ordering::Release);
        ring.set_header_poll_flag(true);

        let mut worked = false;
        let header = ring.shared.header();
        if let Ok(header) = header {
            let tail = header.sq_tail.load(Ordering::Acquire);
            let head = header.sq_head.load(Ordering::Relaxed);
            let available = tail.wrapping_sub(head).min(ring.layout().sq_entries);
            if available > 0 {
                let count = available.min(BATCH);
                if let Some(process) = ring.owner() {
                    let _ = ring.admit_batch(&process, u64::from(count));
                    worked = true;
                }
            }
        }
        super::worker::drain_due();
        ring.shared.drain();
        if worked {
            idle = 0;
            sched::yield_now();
            continue;
        }
        idle = idle.saturating_add(1);
        if idle < SPIN_ROUNDS {
            core::hint::spin_loop();
            continue;
        }
        if idle < SPIN_ROUNDS + YIELD_ROUNDS {
            sched::yield_now();
            continue;
        }
        let deadline = timer::ticks().saturating_add(IDLE_WAKE_TICKS);
        ring.poll_waiters.wait_timeout(deadline);
        idle = 0;
    }
}

macro_rules! poll_entry {
    ($name:ident, $slot:expr) => {
        extern "C" fn $name() -> ! {
            run($slot)
        }
    };
}

poll_entry!(poll_zero, 0);
poll_entry!(poll_one, 1);
poll_entry!(poll_two, 2);
poll_entry!(poll_three, 3);
poll_entry!(poll_four, 4);
poll_entry!(poll_five, 5);
poll_entry!(poll_six, 6);
poll_entry!(poll_seven, 7);
