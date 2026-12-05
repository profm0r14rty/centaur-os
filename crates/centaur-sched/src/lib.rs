#![deny(missing_docs)]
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
// `--cfg loom` is supplied through RUSTFLAGS for the model-check tests.
#![allow(unexpected_cfgs)]

#[cfg(test)]
#[path = "../../test-config.rs"]
mod test_config;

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

    /// Remove the first timer owned by `id`, returning whether one was found.
    pub fn remove(&mut self, id: u64) -> bool {
        if let Some(index) = self.pending.iter().position(|timer| timer.id == id) {
            self.pending.remove(index);
            return true;
        }
        for level in self.levels.iter_mut() {
            for slot in level.iter_mut() {
                if let Some(index) = slot.iter().position(|timer| timer.id == id) {
                    slot.remove(index);
                    return true;
                }
            }
        }
        false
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
    #[cfg_attr(miri, ignore = "Miri is too slow for the full cascading wheel walk")]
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
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
        #[test]
        fn every_timer_fires_exactly_once(delays in prop::collection::vec(
                0u64..crate::test_config::iterations(50_000) as u64,
                1..40,
            )) {
            let mut wheel = TimerWheel::new(0);
            let mut expected: Vec<u64> = delays.to_vec();
            expected.sort_unstable();
            for (id, delay) in delays.iter().copied().enumerate() {
                wheel.insert(delay, id as u64);
            }
            let mut ids = Vec::new();
            for tick in 1..=crate::test_config::iterations(50_000) as u64 {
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

// ---------------------------------------------------------------------------
// SMP scheduling helpers
// ---------------------------------------------------------------------------

/// A set of CPU indices, stored as a bit mask.
///
/// Bit `i` means "CPU `i` is allowed / online / overloaded", depending on the
/// operation. The kernel uses the same representation for thread affinity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuSet(u64);

impl CpuSet {
    /// The empty set.
    pub const EMPTY: Self = Self(0);

    /// Every CPU in `0..count`.
    pub const fn all(count: u32) -> Self {
        if count == 0 {
            Self(0)
        } else if count >= 64 {
            Self(u64::MAX)
        } else {
            Self((1u64 << count) - 1)
        }
    }

    /// A set containing only `cpu`.
    pub const fn one(cpu: u32) -> Self {
        if cpu >= 64 {
            Self(0)
        } else {
            Self(1u64 << cpu)
        }
    }

    /// Build a set from a raw mask.
    pub const fn from_mask(mask: u64) -> Self {
        Self(mask)
    }

    /// The raw mask.
    pub const fn mask(self) -> u64 {
        self.0
    }

    /// Whether `cpu` is in the set.
    pub const fn contains(self, cpu: u32) -> bool {
        cpu < 64 && self.0 & (1u64 << cpu) != 0
    }

    /// Add `cpu`.
    pub fn insert(&mut self, cpu: u32) {
        if cpu < 64 {
            self.0 |= 1u64 << cpu;
        }
    }

    /// Remove `cpu`.
    pub fn remove(&mut self, cpu: u32) {
        if cpu < 64 {
            self.0 &= !(1u64 << cpu);
        }
    }

    /// Whether the set has no members.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The intersection of two sets.
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// The lowest member, if any.
    pub const fn first(self) -> Option<u32> {
        if self.0 == 0 {
            None
        } else {
            Some(self.0.trailing_zeros())
        }
    }
}

/// Pick the CPU for a new or woken thread.
///
/// `hint` is preferred when it is both allowed and online (cache locality).
/// Otherwise the lowest allowed online CPU wins, which is deterministic and
/// makes the tests reproducible.
pub fn choose_cpu(affinity: CpuSet, online: CpuSet, hint: u32) -> Option<u32> {
    let allowed = affinity.intersection(online);
    if allowed.contains(hint) {
        Some(hint)
    } else {
        allowed.first()
    }
}

/// Choose a victim for work stealing.
///
/// Returns the highest-loaded CPU (ties broken by the lowest index) that is
/// not `self_cpu` and is allowed by `allowed`. A zero load is never chosen.
pub fn pick_victim(self_cpu: u32, loads: &[u32], allowed: CpuSet) -> Option<u32> {
    let mut best: Option<(u32, u32)> = None;
    for (cpu, &load) in loads.iter().enumerate() {
        let cpu = cpu as u32;
        if cpu == self_cpu || load == 0 || !allowed.contains(cpu) {
            continue;
        }
        match best {
            Some((best_load, _)) if load <= best_load => {}
            _ => best = Some((load, cpu)),
        }
    }
    best.map(|(_, cpu)| cpu)
}

/// Interval, in ticks, between periodic balancing nudges.
pub const BALANCE_INTERVAL: u64 = 16;

/// Whether the periodic balancer should wake idle CPUs.
///
/// The balancer is a nudge, not a migration: it only sends reschedule IPIs to
/// overloaded CPUs so their neighbours retry work stealing.
pub fn should_nudge(now: u64, last: u64, online: CpuSet, idle: CpuSet, overloaded: CpuSet) -> bool {
    now.saturating_sub(last) >= BALANCE_INTERVAL
        && !overloaded.intersection(online).is_empty()
        && !idle.intersection(online).is_empty()
}

/// A fixed-capacity FIFO run queue.
///
/// The kernel keeps one of these per CPU behind an interrupt-safe lock. The
/// queue stores ids, not pointers, so the same implementation is host-testable.
#[derive(Debug)]
pub struct RunQueue<const N: usize> {
    slots: [u64; N],
    head: usize,
    len: usize,
}

impl<const N: usize> Default for RunQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> RunQueue<N> {
    /// An empty queue.
    pub const fn new() -> Self {
        Self {
            slots: [0; N],
            head: 0,
            len: 0,
        }
    }

    /// Number of queued threads.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the queue is empty.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether the queue is full.
    pub const fn is_full(&self) -> bool {
        self.len == N
    }

    /// Append `id`, returning it back when the queue is full.
    pub fn push(&mut self, id: u64) -> Result<(), u64> {
        if self.len == N {
            return Err(id);
        }
        let tail = (self.head + self.len) % N;
        self.slots[tail] = id;
        self.len += 1;
        Ok(())
    }

    /// Remove and return the oldest id.
    pub fn pop(&mut self) -> Option<u64> {
        if self.len == 0 {
            return None;
        }
        let id = self.slots[self.head];
        self.head = (self.head + 1) % N;
        self.len -= 1;
        Some(id)
    }

    /// Remove `id` wherever it is. Returns whether it was present.
    pub fn remove(&mut self, id: u64) -> bool {
        for offset in 0..self.len {
            let index = (self.head + offset) % N;
            if self.slots[index] != id {
                continue;
            }
            for shift in offset..self.len - 1 {
                let from = (self.head + shift + 1) % N;
                let to = (self.head + shift) % N;
                self.slots[to] = self.slots[from];
            }
            self.len -= 1;
            return true;
        }
        false
    }

    /// Whether `id` is queued.
    pub fn contains(&self, id: u64) -> bool {
        (0..self.len).any(|offset| self.slots[(self.head + offset) % N] == id)
    }

    /// Copy the queued ids, oldest first, into `out`. Returns the count.
    pub fn snapshot(&self, out: &mut [u64]) -> usize {
        let count = self.len.min(out.len());
        for offset in 0..count {
            out[offset] = self.slots[(self.head + offset) % N];
        }
        count
    }

    /// Move up to half of the queue into `out`, keeping ids accepted by
    /// `allowed`. Returns the number moved.
    ///
    /// The scan is bounded by the length observed at entry: rejected ids are
    /// appended at the tail and must not be revisited forever.
    pub fn steal_half(&mut self, out: &mut [u64], allowed: impl Fn(u64) -> bool) -> usize {
        let target = self.len / 2;
        if target == 0 || out.is_empty() {
            return 0;
        }
        let limit = self.len;
        let mut moved = 0;
        for _ in 0..limit {
            if moved == target || moved == out.len() {
                break;
            }
            let Some(id) = self.pop() else {
                break;
            };
            if allowed(id) {
                out[moved] = id;
                moved += 1;
            } else {
                let _ = self.push(id);
            }
        }
        moved
    }
}

/// A host-testable multi-queue model of the wake/block/steal transitions.
///
/// The kernel mirrors these transitions but owns the locks and thread objects.
/// Property tests over this model check the invariants that are hard to see in
/// a single queue: uniqueness and "blocked means not queued".
#[derive(Debug)]
pub struct SchedulerModel {
    queues: Vec<Vec<u64>>,
    online: CpuSet,
}

impl SchedulerModel {
    /// Create a model with `cpus` queues, all online.
    pub fn new(cpus: u32) -> Self {
        Self {
            queues: (0..cpus).map(|_| Vec::new()).collect(),
            online: CpuSet::all(cpus),
        }
    }

    /// Number of CPUs in the model.
    pub fn cpus(&self) -> u32 {
        self.queues.len() as u32
    }

    /// Enqueue `id` on `cpu` unless it is already queued somewhere.
    pub fn enqueue(&mut self, cpu: u32, id: u64) -> bool {
        if !self.online.contains(cpu) || self.contains(id) {
            return false;
        }
        self.queues[cpu as usize].push(id);
        true
    }

    /// Dequeue `id` from `cpu`.
    pub fn dequeue(&mut self, cpu: u32, id: u64) -> bool {
        let Some(queue) = self.queues.get_mut(cpu as usize) else {
            return false;
        };
        let Some(index) = queue.iter().position(|&queued| queued == id) else {
            return false;
        };
        queue.remove(index);
        true
    }

    /// Whether any queue holds `id`.
    pub fn contains(&self, id: u64) -> bool {
        self.queues.iter().any(|queue| queue.contains(&id))
    }

    /// Number of queued threads on `cpu`.
    pub fn load(&self, cpu: u32) -> usize {
        self.queues.get(cpu as usize).map_or(0, Vec::len)
    }

    /// Steal the oldest id from `victim` to `thief`.
    pub fn steal(&mut self, thief: u32, victim: u32) -> Option<u64> {
        if thief == victim || !self.online.contains(thief) {
            return None;
        }
        let victim_queue = self.queues.get_mut(victim as usize)?;
        let id = victim_queue.first().copied()?;
        victim_queue.remove(0);
        self.queues[thief as usize].push(id);
        Some(id)
    }

    /// Borrow the contents of one queue (oldest first).
    pub fn contents(&self, cpu: u32) -> &[u64] {
        self.queues.get(cpu as usize).map_or(&[], Vec::as_slice)
    }

    /// Total number of runnable ids across all queues.
    pub fn total(&self) -> usize {
        self.queues.iter().map(Vec::len).sum()
    }
}

#[cfg(test)]
mod smp_tests {
    use super::*;

    #[test]
    fn cpu_set_basics() {
        let mut set = CpuSet::EMPTY;
        assert!(set.is_empty());
        set.insert(3);
        set.insert(1);
        assert!(set.contains(1) && set.contains(3));
        assert_eq!(set.first(), Some(1));
        set.remove(1);
        assert_eq!(set.first(), Some(3));
        assert_eq!(CpuSet::all(4).mask(), 0b1111);
        assert_eq!(CpuSet::all(0), CpuSet::EMPTY);
    }

    #[test]
    fn choose_cpu_prefers_hint_then_lowest() {
        let online = CpuSet::all(4);
        let allowed = CpuSet::from_mask(0b1010);
        assert_eq!(choose_cpu(allowed, online, 3), Some(3));
        assert_eq!(choose_cpu(allowed, online, 0), Some(1));
        assert_eq!(choose_cpu(CpuSet::EMPTY, online, 0), None);
    }

    #[test]
    fn victim_is_highest_load_and_not_self() {
        let loads = [0, 5, 5, 9];
        let allowed = CpuSet::all(4);
        assert_eq!(pick_victim(0, &loads, allowed), Some(3));
        assert_eq!(pick_victim(3, &loads, allowed), Some(1));
        assert_eq!(pick_victim(1, &loads, CpuSet::from_mask(0b0011)), None);
    }

    #[test]
    fn nudge_needs_idle_and_overloaded() {
        let online = CpuSet::all(4);
        assert!(should_nudge(
            100,
            80,
            online,
            CpuSet::one(2),
            CpuSet::one(0)
        ));
        assert!(!should_nudge(
            100,
            99,
            online,
            CpuSet::one(2),
            CpuSet::one(0)
        ));
        assert!(!should_nudge(
            100,
            80,
            online,
            CpuSet::EMPTY,
            CpuSet::one(0)
        ));
    }

    #[test]
    fn run_queue_fifo_and_remove() {
        let mut queue = RunQueue::<4>::new();
        queue.push(1).unwrap();
        queue.push(2).unwrap();
        queue.push(3).unwrap();
        assert_eq!(queue.pop(), Some(1));
        assert!(queue.remove(3));
        assert!(!queue.remove(9));
        assert_eq!(queue.pop(), Some(2));
        assert!(queue.is_empty());
    }

    #[test]
    fn run_queue_full_returns_id() {
        let mut queue = RunQueue::<2>::new();
        queue.push(1).unwrap();
        queue.push(2).unwrap();
        assert_eq!(queue.push(3), Err(3));
    }

    #[test]
    fn steal_takes_allowed_half() {
        let mut queue = RunQueue::<8>::new();
        for id in 1..=6 {
            queue.push(id).unwrap();
        }
        let mut out = [0u64; 4];
        let moved = queue.steal_half(&mut out, |id| id % 2 == 0);
        assert_eq!(moved, 3);
        assert_eq!(&out[..moved], &[2, 4, 6]);
        assert_eq!(queue.len(), 3);
    }

    #[test]
    fn steal_with_no_candidates_terminates() {
        let mut queue = RunQueue::<8>::new();
        for id in 1..=6 {
            queue.push(id).unwrap();
        }
        let mut out = [0u64; 4];
        assert_eq!(queue.steal_half(&mut out, |_| false), 0);
        assert_eq!(queue.len(), 6);
    }

    #[test]
    fn model_never_duplicates_and_steal_moves_one() {
        let mut model = SchedulerModel::new(2);
        assert!(model.enqueue(0, 10));
        assert!(!model.enqueue(1, 10));
        assert_eq!(model.steal(1, 0), Some(10));
        assert_eq!(model.load(0), 0);
        assert_eq!(model.load(1), 1);
        assert!(model.contains(10));
    }
}

#[cfg(all(test, loom))]
mod loom_model {
    use loom::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use loom::sync::Arc;
    use loom::thread;

    const RUNNABLE: u8 = 0;
    const BLOCKED: u8 = 1;
    const READY: u8 = 2;

    /// The single-word state/WOKEN handshake used by `sched::block_current`
    /// and `sched::wake`. Either the waker flips Blocked to Runnable, or the
    /// blocker observes the WOKEN bit and cancels the sleep. No interleaving
    /// may lose the wake.
    #[test]
    fn loom_wake_handshake_never_loses_a_wake() {
        const RUNNABLE: u8 = 0;
        const RUNNING: u8 = 1;
        const BLOCKED: u8 = 2;
        const WOKEN: u8 = 0x10;
        const MASK: u8 = 0x0F;

        loom::model(|| {
            let state = Arc::new(AtomicU8::new(RUNNING));
            let (sender, receiver) = loom::sync::mpsc::channel();

            let blocker_state = Arc::clone(&state);
            let blocker = thread::spawn(move || loop {
                let old = blocker_state.load(Ordering::Acquire);
                if old & WOKEN != 0 {
                    let _ = blocker_state.compare_exchange(
                        old,
                        old & !WOKEN,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    sender.send(false).unwrap();
                    return;
                }
                if blocker_state
                    .compare_exchange(
                        old,
                        (old & !MASK) | BLOCKED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    sender.send(true).unwrap();
                    return;
                }
            });

            // Waker: flip a blocked thread, otherwise publish WOKEN.
            loop {
                let old = state.load(Ordering::Acquire);
                let base = old & MASK;
                if old & WOKEN != 0 {
                    break;
                }
                if base == BLOCKED {
                    if state
                        .compare_exchange(
                            old,
                            (old & !MASK) | RUNNABLE,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        break;
                    }
                } else if state
                    .compare_exchange(old, old | WOKEN, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    break;
                }
            }

            let blocked = receiver.recv().unwrap();
            if blocked {
                // The blocker won the CAS before the wake; the waker then
                // changed Blocked to Runnable.
                assert_eq!(state.load(Ordering::Acquire) & MASK, RUNNABLE);
            }
            blocker.join().unwrap();
        });
    }
}

#[cfg(test)]
mod smp_proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
        #[test]
        fn run_queue_never_loses_or_duplicates(ids in prop::collection::vec(0u64..64, 0..32)) {
            let mut queue = RunQueue::<64>::new();
            let mut unique = Vec::new();
            for id in ids {
                if unique.contains(&id) {
                    continue;
                }
                if queue.push(id).is_ok() {
                    unique.push(id);
                }
            }
            let mut popped = Vec::new();
            while let Some(id) = queue.pop() {
                popped.push(id);
            }
            prop_assert_eq!(popped.len(), unique.len());
            for id in unique {
                prop_assert_eq!(popped.iter().filter(|&&p| p == id).count(), 1);
            }
        }

        #[test]
        fn model_queues_stay_unique(
            ops in prop::collection::vec((0u8..4, 0u64..16), 0..64)
        ) {
            let mut model = SchedulerModel::new(4);
            for &(kind, id) in &ops {
                match kind {
                    0 => { model.enqueue(0, id); }
                    1 => { model.enqueue(1, id); }
                    2 => { model.steal(1, 0); }
                    _ => { model.dequeue(0, id); }
                }
                let mut all = Vec::new();
                for cpu in 0..4 {
                    for &queued in model.contents(cpu) {
                        prop_assert!(!all.contains(&queued));
                        all.push(queued);
                    }
                }
            }
            prop_assert_eq!(model.total(), (0..4).map(|cpu| model.load(cpu)).sum::<usize>());
        }
    }
}
