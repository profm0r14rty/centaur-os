//! Pure scheduling policy and timer wheel for the Chiron kernel.
//!
//! The kernel owns thread objects, stacks, and assembly. Everything that can be
//! decided from plain integers lives here so it can be unit- and property-tested
//! on the host without a scheduler or an interrupt controller:
//!
//! * [`Class`] and [`pick_next`] implement three priority classes with
//!   round-robin selection inside a class and aging across classes.
//! * [`slice_for`] assigns a time slice per class.
//! * [`TimerWheel`] is a four-level hashed timer wheel used by `sleep_until`.
//!
//! The policy is intentionally small and deterministic: given the same
//! candidates and the same `last` thread, it always selects the same next
//! thread. That makes the kernel's qtest reproducible.

#![no_std]

extern crate alloc;

use alloc::vec::Vec;

/// Scheduling class. Lower numeric values run first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Latency-sensitive work. Always selected before [`Class::Normal`].
    Realtime = 0,
    /// Ordinary kernel threads.
    Normal = 1,
    /// Per-CPU idle loop; selected only when nothing else is runnable.
    Idle = 2,
}

impl Class {
    /// Decode a class stored in a thread object.
    pub const fn from_u8(value: u8) -> Self {
        match value {
            0 => Class::Realtime,
            1 => Class::Normal,
            _ => Class::Idle,
        }
    }

    /// Encode the class as a byte.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Time slice, in timer ticks, for a class.
///
/// Realtime threads get the longest slice so they can finish a short critical
/// burst without being disturbed; normal threads rotate every few ticks; the
/// idle loop yields immediately.
pub const fn slice_for(class: Class) -> u32 {
    match class {
        Class::Realtime => 8,
        Class::Normal => 4,
        Class::Idle => 1,
    }
}

/// Number of ticks a runnable normal thread may wait before it is aged into the
/// realtime class for selection purposes.
///
/// Aging is deliberately generous: it exists to bound starvation, not to turn
/// every workload realtime.
pub const AGING_TICKS: u32 = 100;

/// One runnable candidate considered by [`pick_next`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// Stable thread identifier.
    pub id: u64,
    /// Base scheduling class.
    pub class: Class,
    /// Ticks spent runnable without being selected.
    pub waited: u32,
}

impl Candidate {
    /// Build a candidate record.
    pub const fn new(id: u64, class: Class, waited: u32) -> Self {
        Self { id, class, waited }
    }

    /// Class used for selection, after aging.
    pub const fn effective_class(&self) -> Class {
        match self.class {
            Class::Normal if self.waited >= AGING_TICKS => Class::Realtime,
            other => other,
        }
    }
}

/// Select the next thread from `candidates`.
///
/// `last` is the identifier of the thread that ran most recently. The scan
/// starts just after it in slice order, which gives round-robin behaviour within
/// a class. Candidates with a better (lower) effective class always win. The
/// function returns `None` when no candidate is runnable.
pub fn pick_next(candidates: &[Candidate], last: u64) -> Option<u64> {
    let start = match candidates.iter().position(|candidate| candidate.id == last) {
        Some(index) => (index + 1) % candidates.len().max(1),
        None => 0,
    };

    let mut best: Option<(Class, u64)> = None;
    for offset in 0..candidates.len() {
        let candidate = &candidates[(start + offset) % candidates.len()];
        let class = candidate.effective_class();
        match best {
            None => best = Some((class, candidate.id)),
            Some((best_class, _)) if class < best_class => best = Some((class, candidate.id)),
            Some(_) => {}
        }
    }
    best.map(|(_, id)| id)
}

/// A timer waiting for `deadline` (absolute ticks) to fire for `id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timer {
    /// Absolute tick at which the timer expires.
    pub deadline: u64,
    /// Opaque owner identifier (a thread id in the kernel).
    pub id: u64,
}

/// Number of slots per timer-wheel level.
const SLOTS: usize = 64;
/// Bits covered by one level (`log2(SLOTS)`).
const LEVEL_BITS: u32 = 6;
/// Number of cascading levels.
const LEVELS: usize = 4;

/// A four-level hashed timer wheel.
///
/// Level 0 covers the next 64 ticks, level 1 the next 4096, level 2 the next
/// 262144, and level 3 everything beyond. Advancing one tick drains one level-0
/// bucket and cascades the higher levels at their wrap boundaries. Timers are
/// returned in deadline order when several expire on the same tick.
#[derive(Debug)]
pub struct TimerWheel {
    now: u64,
    /// Timers that were already due when they were inserted.
    pending: Vec<Timer>,
    levels: [Vec<Vec<Timer>>; LEVELS],
}

impl TimerWheel {
    /// Create an empty wheel whose current tick is `now`.
    pub fn new(now: u64) -> Self {
        let levels = core::array::from_fn(|_| {
            let mut slots = Vec::with_capacity(SLOTS);
            for _ in 0..SLOTS {
                slots.push(Vec::new());
            }
            slots
        });
        Self {
            now,
            pending: Vec::new(),
            levels,
        }
    }

    /// Current tick.
    pub const fn now(&self) -> u64 {
        self.now
    }

    /// Number of pending timers.
    pub fn len(&self) -> usize {
        self.pending.len()
            + self
                .levels
                .iter()
                .flat_map(|level| level.iter())
                .map(Vec::len)
                .sum::<usize>()
    }

    /// Whether the wheel holds no timers.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Insert a timer. An already due timer is inserted at the current tick so
    /// it fires on the next [`TimerWheel::advance`].
    pub fn insert(&mut self, deadline: u64, id: u64) {
        self.insert_from(self.now, deadline, id);
    }

    /// Insert a timer relative to `now` (used while advancing).
    fn insert_from(&mut self, now: u64, deadline: u64, id: u64) {
        let deadline = deadline.max(now);
        if deadline <= now {
            self.pending.push(Timer { deadline, id });
            return;
        }
        let level = level_for(deadline.saturating_sub(now));
        let slot = slot_for(deadline, level);
        self.levels[level][slot].push(Timer { deadline, id });
    }

    /// Advance the wheel to `target`, returning every expired timer.
    ///
    /// `target` must not move backwards; a smaller value is treated as the
    /// current tick. Interrupts are expected to be disabled by the caller, so
    /// this method is not internally synchronised.
    pub fn advance(&mut self, target: u64) -> Vec<Timer> {
        let mut expired = Vec::new();
        let mut pending = core::mem::take(&mut self.pending);
        pending.retain(|timer| {
            if timer.deadline <= target {
                expired.push(*timer);
                false
            } else {
                true
            }
        });
        self.pending = pending;
        if target <= self.now {
            expired.sort_by_key(|timer| timer.deadline);
            return expired;
        }
        let mut tick = self.now;
        while tick < target {
            tick += 1;
            // Cascade higher levels before draining level 0 so a timer that is
            // due on this exact tick is re-inserted into the bucket we are
            // about to process.
            for level in (1..LEVELS).rev() {
                let step = 1u64 << (LEVEL_BITS * level as u32);
                if tick.is_multiple_of(step) {
                    let slot = slot_for(tick, level);
                    self.cascade(tick, level, slot);
                }
            }
            let slot = slot_for(tick, 0);
            let due = core::mem::take(&mut self.levels[0][slot]);
            for timer in due {
                if timer.deadline <= tick {
                    expired.push(timer);
                } else {
                    self.insert_from(tick, timer.deadline, timer.id);
                }
            }
        }
        self.now = target;
        expired.sort_by_key(|timer| timer.deadline);
        expired
    }

    /// Move one higher-level bucket into lower levels relative to `now`.
    fn cascade(&mut self, now: u64, level: usize, slot: usize) {
        let timers = core::mem::take(&mut self.levels[level][slot]);
        for timer in timers {
            self.insert_from(now, timer.deadline, timer.id);
        }
    }
}

/// Choose the wheel level for a delay in ticks.
fn level_for(delta: u64) -> usize {
    let mut level = 0;
    let mut limit = 1u64 << LEVEL_BITS;
    while level + 1 < LEVELS && delta >= limit {
        level += 1;
        limit <<= LEVEL_BITS;
    }
    level
}

/// Bucket index for `deadline` at `level`.
fn slot_for(deadline: u64, level: usize) -> usize {
    ((deadline >> (LEVEL_BITS * level as u32)) & (SLOTS as u64 - 1)) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn realtime_wins_over_normal_and_idle() {
        let candidates = [
            Candidate::new(1, Class::Idle, 0),
            Candidate::new(2, Class::Normal, 0),
            Candidate::new(3, Class::Realtime, 0),
        ];
        assert_eq!(pick_next(&candidates, 0), Some(3));
    }

    #[test]
    fn round_robin_rotates_after_last() {
        let candidates = [
            Candidate::new(1, Class::Normal, 0),
            Candidate::new(2, Class::Normal, 0),
            Candidate::new(3, Class::Normal, 0),
        ];
        assert_eq!(pick_next(&candidates, 0), Some(1));
        assert_eq!(pick_next(&candidates, 1), Some(2));
        assert_eq!(pick_next(&candidates, 2), Some(3));
        assert_eq!(pick_next(&candidates, 3), Some(1));
    }

    #[test]
    fn aging_promotes_a_starved_normal_thread() {
        let candidates = [
            Candidate::new(1, Class::Normal, 0),
            Candidate::new(2, Class::Normal, AGING_TICKS),
        ];
        assert_eq!(pick_next(&candidates, 1), Some(2));
        let not_yet = [
            Candidate::new(1, Class::Normal, 0),
            Candidate::new(2, Class::Normal, AGING_TICKS - 1),
        ];
        assert_eq!(pick_next(&not_yet, 1), Some(2));
    }

    #[test]
    fn empty_candidate_list_selects_nothing() {
        assert_eq!(pick_next(&[], 7), None);
    }

    #[test]
    fn slices_are_ordered_by_class() {
        assert!(slice_for(Class::Realtime) >= slice_for(Class::Normal));
        assert!(slice_for(Class::Normal) >= slice_for(Class::Idle));
    }

    #[test]
    fn wheel_expires_in_deadline_order() {
        let mut wheel = TimerWheel::new(0);
        wheel.insert(10, 1);
        wheel.insert(3, 2);
        wheel.insert(10, 3);
        wheel.insert(200, 4);
        let expired = wheel.advance(2);
        assert!(expired.is_empty());
        let expired = wheel.advance(10);
        assert_eq!(
            expired,
            alloc::vec![
                Timer { deadline: 3, id: 2 },
                Timer {
                    deadline: 10,
                    id: 1
                },
                Timer {
                    deadline: 10,
                    id: 3
                }
            ]
        );
        assert_eq!(wheel.len(), 1);
        let expired = wheel.advance(200);
        assert_eq!(
            expired,
            alloc::vec![Timer {
                deadline: 200,
                id: 4
            }]
        );
        assert!(wheel.is_empty());
    }

    #[test]
    fn wheel_cascades_across_every_level() {
        let mut wheel = TimerWheel::new(0);
        let deadlines = [63u64, 64, 65, 4095, 4096, 4097, 262_143, 262_144];
        for (id, deadline) in deadlines.iter().copied().enumerate() {
            wheel.insert(deadline, id as u64);
        }
        let mut fired = Vec::new();
        let mut now = 0;
        while now < 300_000 {
            now += 1;
            fired.extend(wheel.advance(now));
        }
        assert_eq!(fired.len(), deadlines.len());
        for (timer, expected) in fired.iter().zip(deadlines) {
            assert_eq!(timer.deadline, expected);
        }
    }

    #[test]
    fn wheel_epsilon_clamps_past_deadlines() {
        let mut wheel = TimerWheel::new(100);
        wheel.insert(50, 9);
        assert_eq!(wheel.len(), 1);
        let expired = wheel.advance(101);
        assert_eq!(
            expired,
            alloc::vec![Timer {
                deadline: 100,
                id: 9
            }]
        );
    }

    proptest! {
        #[test]
        fn every_timer_fires_exactly_once(delays in prop::collection::vec(0u64..50_000, 1..40)) {
            let mut wheel = TimerWheel::new(0);
            let mut expected: Vec<u64> = delays.to_vec();
            expected.sort_unstable();
            for (id, delay) in delays.iter().copied().enumerate() {
                wheel.insert(delay, id as u64);
            }
            let mut ids = Vec::new();
            for tick in 1..=50_000u64 {
                for timer in wheel.advance(tick) {
                    ids.push(timer.id);
                }
            }
            let mut deadlines: Vec<u64> = ids
                .iter()
                .map(|id| delays[*id as usize])
                .collect();
            deadlines.sort_unstable();
            prop_assert_eq!(deadlines, expected);
            prop_assert!(wheel.is_empty());
        }
    }
}
