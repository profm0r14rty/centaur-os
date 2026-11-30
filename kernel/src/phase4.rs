//! Phase 4 self-tests: context switches, scheduling, sleep, and locking.
//!
//! The tests run from the boot thread after the scheduler and heap are online.
//! They deliberately use real threads, real timer ticks, and the real sleeping
//! primitives; the cooperative switching test also works when the timer is
//! unavailable, while the fairness/preemption/sleep tests require it.
//!
//! Every test prints a single `QTEST:` line only after checking its invariants,
//! so `cargo xtask qtest` can assert on the serial output.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_sched::Class;

use crate::sync::{Condvar, LazyLock, Mutex, Once, Semaphore, WaitQueue};
use crate::{cpu, percpu, sched, thread, timer};

/// Id of the boot thread, used by workers to wake the test driver.
static MAIN_ID: AtomicU64 = AtomicU64::new(0);

/// Run every Phase 4 test. Returns `true` when all checks pass.
pub fn run() -> bool {
    if !sched::is_ready() {
        return false;
    }
    MAIN_ID.store(thread::current_id(), Ordering::Release);
    let mut passed = true;
    passed &= threads_test();
    if timer::tick_hz() > 0 {
        passed &= fairness_test();
        passed &= sleep_test();
        passed &= preemption_test();
    }
    passed &= synchronisation_test();
    crate::kprintln!(
        "QTEST: scheduler stats switches={} threads={}",
        sched::switches(),
        sched::thread_count()
    );
    passed
}

// ---------------------------------------------------------------------------
// MG 4.1: two threads alternate by explicit yield.
// ---------------------------------------------------------------------------

static A_COUNT: AtomicU64 = AtomicU64::new(0);
static B_COUNT: AtomicU64 = AtomicU64::new(0);
static LAST_RUNNER: AtomicU64 = AtomicU64::new(0);
static ALTERNATION_ERRORS: AtomicU64 = AtomicU64::new(0);
static STATE_ERRORS: AtomicU64 = AtomicU64::new(0);
static THREAD_DONE: AtomicU64 = AtomicU64::new(0);
/// Workers do not start their swap loop until the boot thread has spawned both.
///
/// `thread_start` executes `sti` before calling the entry function, so a timer
/// tick can preempt a worker between entry and its first `cli`. Arming after
/// both are runnable keeps that window out of the strict A/B sequence.
static YIELD_ARMED: AtomicBool = AtomicBool::new(false);

extern "C" fn worker_a() -> ! {
    yield_worker(1, &A_COUNT)
}

extern "C" fn worker_b() -> ! {
    yield_worker(2, &B_COUNT)
}

fn yield_worker(marker: u64, count: &AtomicU64) -> ! {
    // This test is about *explicit* switches. Mask the timer so a tick cannot
    // interleave an extra preemption and make the A/B sequence ambiguous; the
    // preemption test covers timer-driven switches separately.
    cpu::disable_interrupts();
    while !YIELD_ARMED.load(Ordering::Acquire) {
        sched::yield_now();
    }
    for _ in 0..1000 {
        let previous = LAST_RUNNER.swap(marker, Ordering::AcqRel);
        if previous != 0 && previous == marker {
            ALTERNATION_ERRORS.fetch_add(1, Ordering::Relaxed);
        }
        count.fetch_add(1, Ordering::Relaxed);
        check_running();
        sched::yield_now();
        check_running();
    }
    THREAD_DONE.fetch_add(1, Ordering::Release);
    thread::exit_current()
}

fn check_running() {
    if sched::state_of(thread::current_id()) != Some(thread::ThreadState::Running) {
        STATE_ERRORS.fetch_add(1, Ordering::Relaxed);
    }
}

fn threads_test() -> bool {
    A_COUNT.store(0, Ordering::Release);
    B_COUNT.store(0, Ordering::Release);
    LAST_RUNNER.store(0, Ordering::Release);
    ALTERNATION_ERRORS.store(0, Ordering::Release);
    STATE_ERRORS.store(0, Ordering::Release);
    THREAD_DONE.store(0, Ordering::Release);
    YIELD_ARMED.store(false, Ordering::Release);

    // Keep the boot thread on the CPU while both workers are created: a timer
    // tick between the two spawns would let A run before B exists and break the
    // strict A/B alternation this test checks. This exercises the per-CPU
    // preemption-disable counter.
    let (a, b) = {
        let _guard = percpu::preempt_disable();
        (
            sched::spawn_kernel("thread-a", worker_a),
            sched::spawn_kernel("thread-b", worker_b),
        )
    };
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    // The workers mask interrupts to keep timer preemption out of the explicit
    // A/B sequence. The observer must do the same *before* arming them:
    // otherwise a tick in the window between the store and the mask can rotate
    // the run queue and make the same worker observable twice in a row.
    cpu::disable_interrupts();
    YIELD_ARMED.store(true, Ordering::Release);
    while THREAD_DONE.load(Ordering::Acquire) < 2 {
        // The observer is runnable between the two workers' yields. Clearing
        // the marker means an A-observer-A sequence is not mistaken for the
        // scheduler running A twice in a row; a real double pick still is.
        LAST_RUNNER.store(0, Ordering::Release);
        sched::yield_now();
    }
    cpu::enable_interrupts();
    let a_count = A_COUNT.load(Ordering::Acquire);
    let b_count = B_COUNT.load(Ordering::Acquire);
    let alternation = ALTERNATION_ERRORS.load(Ordering::Acquire);
    let states = STATE_ERRORS.load(Ordering::Acquire);
    let passed = a_count == 1000
        && b_count == 1000
        && alternation == 0
        && states == 0
        // A reaped thread disappears from the table, so `None` also means it
        // exited; a leftover `Dead` entry is equally acceptable.
        && matches!(
            sched::state_of(a),
            None | Some(thread::ThreadState::Dead)
        )
        && matches!(
            sched::state_of(b),
            None | Some(thread::ThreadState::Dead)
        );
    if passed {
        crate::kprintln!(
            "QTEST: thread switch ok yields={} alternation=ok states=ok",
            a_count + b_count
        );
    } else {
        crate::kprintln!(
            "QTEST: thread switch FAILED a={} b={} alternation={} states={}",
            a_count,
            b_count,
            alternation,
            states
        );
    }
    passed
}

// ---------------------------------------------------------------------------
// MG 4.2: fairness, sleep accuracy, and realtime preemption.
// ---------------------------------------------------------------------------

const FAIR_THREADS: usize = 8;
static FAIR_COUNTS: [AtomicU64; FAIR_THREADS] = [const { AtomicU64::new(0) }; FAIR_THREADS];
static FAIR_SLOT: AtomicU64 = AtomicU64::new(0);
static FAIR_READY: AtomicU64 = AtomicU64::new(0);
static FAIR_GO: AtomicBool = AtomicBool::new(false);
static FAIR_STOP: AtomicBool = AtomicBool::new(false);
static FAIR_DONE: AtomicU64 = AtomicU64::new(0);

extern "C" fn fairness_worker() -> ! {
    let slot = FAIR_SLOT.fetch_add(1, Ordering::AcqRel) as usize;
    // Wait until the driver has spawned every worker before counting, so a
    // worker that was spawned a millisecond earlier cannot get a head start.
    FAIR_READY.fetch_add(1, Ordering::Release);
    while !FAIR_GO.load(Ordering::Acquire) {
        sched::yield_now();
    }
    if slot < FAIR_THREADS {
        while !FAIR_STOP.load(Ordering::Acquire) {
            FAIR_COUNTS[slot].fetch_add(1, Ordering::Relaxed);
        }
    }
    FAIR_DONE.fetch_add(1, Ordering::Release);
    sched::wake(MAIN_ID.load(Ordering::Acquire));
    thread::exit_current()
}

fn fairness_test() -> bool {
    for counter in &FAIR_COUNTS {
        counter.store(0, Ordering::Release);
    }
    FAIR_SLOT.store(0, Ordering::Release);
    FAIR_READY.store(0, Ordering::Release);
    FAIR_GO.store(false, Ordering::Release);
    FAIR_STOP.store(false, Ordering::Release);
    FAIR_DONE.store(0, Ordering::Release);

    for _ in 0..FAIR_THREADS {
        if sched::spawn("fair", fairness_worker, Class::Normal).is_none() {
            return false;
        }
    }
    wait_until(&FAIR_READY, FAIR_THREADS as u64);
    FAIR_GO.store(true, Ordering::Release);
    sched::sleep_ms(150);
    FAIR_STOP.store(true, Ordering::Release);
    wait_until(&FAIR_DONE, FAIR_THREADS as u64);

    let mut min = u64::MAX;
    let mut max = 0u64;
    let mut sum = 0u64;
    let mut line = alloc::string::String::new();
    for (index, counter) in FAIR_COUNTS.iter().enumerate() {
        let value = counter.load(Ordering::Acquire);
        min = min.min(value);
        max = max.max(value);
        sum = sum.saturating_add(value);
        use core::fmt::Write as _;
        let _ = write!(line, "{}={} ", index, value);
    }
    let average = sum / FAIR_THREADS as u64;
    let tolerance = average / 2 + 16;
    let passed = average > 0 && max <= average + tolerance && min + tolerance >= average;
    if passed {
        crate::kprintln!(
            "QTEST: scheduler fairness ok avg={} min={} max={}",
            average,
            min,
            max
        );
    } else {
        crate::kprintln!(
            "QTEST: scheduler fairness FAILED avg={} min={} max={} counts={}",
            average,
            min,
            max,
            line
        );
    }
    passed
}

static SLEEP_QUEUE: WaitQueue = WaitQueue::new();

fn sleep_test() -> bool {
    let start = sched::now_ticks();
    // Nobody wakes this queue, so the timer wheel must expire the wait.
    let timed_out = SLEEP_QUEUE.wait_timeout(start.saturating_add(20));
    let elapsed = sched::now_ticks().saturating_sub(start);
    // The wheel is exact in ticks; one extra tick covers the wakeup path.
    let passed = timed_out && (20..=22).contains(&elapsed);
    if passed {
        crate::kprintln!("QTEST: sleep ok ticks={}", elapsed);
    } else {
        crate::kprintln!("QTEST: sleep FAILED ticks={}", elapsed);
    }
    passed
}

static NORMAL_COUNT: AtomicU64 = AtomicU64::new(0);
static STOLEN_COUNT: AtomicU64 = AtomicU64::new(0);
static RT_ACTIVE: AtomicBool = AtomicBool::new(false);
static NORMAL_RUNNING: AtomicBool = AtomicBool::new(false);
static NORMAL_DONE: AtomicU64 = AtomicU64::new(0);

extern "C" fn normal_spinner() -> ! {
    NORMAL_RUNNING.store(true, Ordering::Release);
    while NORMAL_RUNNING.load(Ordering::Relaxed) {
        if RT_ACTIVE.load(Ordering::Relaxed) {
            STOLEN_COUNT.fetch_add(1, Ordering::Relaxed);
        } else {
            NORMAL_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
    NORMAL_DONE.fetch_add(1, Ordering::Release);
    sched::wake(MAIN_ID.load(Ordering::Acquire));
    thread::exit_current()
}

extern "C" fn realtime_spinner() -> ! {
    RT_ACTIVE.store(true, Ordering::Release);
    let start = timer::ticks();
    while timer::ticks().saturating_sub(start) < 20 {
        core::hint::spin_loop();
    }
    RT_ACTIVE.store(false, Ordering::Release);
    sched::wake(MAIN_ID.load(Ordering::Acquire));
    thread::exit_current()
}

fn preemption_test() -> bool {
    NORMAL_COUNT.store(0, Ordering::Release);
    STOLEN_COUNT.store(0, Ordering::Release);
    RT_ACTIVE.store(false, Ordering::Release);
    NORMAL_RUNNING.store(false, Ordering::Release);
    NORMAL_DONE.store(0, Ordering::Release);

    if sched::spawn("normal-spin", normal_spinner, Class::Normal).is_none() {
        return false;
    }
    // Let the normal spinner do some work before the realtime thread exists.
    sched::sleep_ms(25);
    let before = NORMAL_COUNT.load(Ordering::Acquire);
    if sched::spawn("rt-spin", realtime_spinner, Class::Realtime).is_none() {
        NORMAL_RUNNING.store(false, Ordering::Release);
        return false;
    }
    // The realtime thread needs 20 ticks; wait long enough for it to finish and
    // for the normal thread to be resumed afterwards.
    sched::sleep_ms(60);
    NORMAL_RUNNING.store(false, Ordering::Release);
    wait_until(&NORMAL_DONE, 1);

    let after = NORMAL_COUNT.load(Ordering::Acquire);
    let stolen = STOLEN_COUNT.load(Ordering::Acquire);
    let passed = before > 0 && after > before && stolen == 0;
    if passed {
        crate::kprintln!(
            "QTEST: preempt ok before={} after={} stolen={}",
            before,
            after,
            stolen
        );
    } else {
        crate::kprintln!(
            "QTEST: preempt FAILED before={} after={} stolen={}",
            before,
            after,
            stolen
        );
    }
    passed
}

// ---------------------------------------------------------------------------
// MG 4.3: sleeping mutex, semaphore, condvar, once, lazy lock.
// ---------------------------------------------------------------------------

static SHARED: Mutex<u64> = Mutex::new(0);
static MUTEX_DONE: AtomicU64 = AtomicU64::new(0);

extern "C" fn mutex_worker() -> ! {
    for _ in 0..5_000 {
        let mut value = SHARED.lock();
        *value += 1;
    }
    MUTEX_DONE.fetch_add(1, Ordering::Release);
    sched::wake(MAIN_ID.load(Ordering::Acquire));
    thread::exit_current()
}

static SEM: Semaphore = Semaphore::new(0);
static SEM_OK: AtomicBool = AtomicBool::new(false);
static SEM_DONE: AtomicU64 = AtomicU64::new(0);

extern "C" fn semaphore_worker() -> ! {
    SEM.wait();
    SEM_OK.store(true, Ordering::Release);
    SEM_DONE.fetch_add(1, Ordering::Release);
    sched::wake(MAIN_ID.load(Ordering::Acquire));
    thread::exit_current()
}

static CV_MUTEX: Mutex<bool> = Mutex::new(false);
static CV: Condvar = Condvar::new();
static CV_OK: AtomicBool = AtomicBool::new(false);
static CV_DONE: AtomicU64 = AtomicU64::new(0);

extern "C" fn condvar_worker() -> ! {
    let mut ready = CV_MUTEX.lock();
    while !*ready {
        ready = CV.wait(ready);
    }
    CV_OK.store(true, Ordering::Release);
    drop(ready);
    CV_DONE.fetch_add(1, Ordering::Release);
    sched::wake(MAIN_ID.load(Ordering::Acquire));
    thread::exit_current()
}

static ONCE: Once = Once::new();
static ONCE_COUNT: AtomicU64 = AtomicU64::new(0);
static ONCE_DONE: AtomicU64 = AtomicU64::new(0);

extern "C" fn once_worker() -> ! {
    ONCE.call_once(|| {
        ONCE_COUNT.fetch_add(1, Ordering::Relaxed);
    });
    ONCE_DONE.fetch_add(1, Ordering::Release);
    sched::wake(MAIN_ID.load(Ordering::Acquire));
    thread::exit_current()
}

fn synchronisation_test() -> bool {
    *SHARED.lock() = 0;
    MUTEX_DONE.store(0, Ordering::Release);
    if sched::spawn("mutex-a", mutex_worker, Class::Normal).is_none()
        || sched::spawn("mutex-b", mutex_worker, Class::Normal).is_none()
    {
        return false;
    }
    wait_until(&MUTEX_DONE, 2);
    let total = *SHARED.lock();
    let uncontended = SHARED.try_lock().is_some();
    let mutex_ok = total == 10_000 && uncontended;

    SEM_OK.store(false, Ordering::Release);
    SEM_DONE.store(0, Ordering::Release);
    if sched::spawn("sem", semaphore_worker, Class::Normal).is_none() {
        return false;
    }
    sched::sleep_ms(5);
    SEM.signal();
    wait_until(&SEM_DONE, 1);
    let sem_ok = SEM_OK.load(Ordering::Acquire) && SEM.count() == 0 && !SEM.try_wait() && {
        SEM.signal();
        let acquired = SEM.try_wait();
        SEM.signal();
        acquired
    };

    CV_OK.store(false, Ordering::Release);
    CV_DONE.store(0, Ordering::Release);
    *CV_MUTEX.lock() = false;
    if sched::spawn("condvar", condvar_worker, Class::Normal).is_none() {
        return false;
    }
    sched::sleep_ms(10);
    {
        let mut ready = CV_MUTEX.lock();
        *ready = true;
        CV.notify_one();
        // No waiters remain, but exercise the broadcast path too.
        CV.notify_all();
    }
    wait_until(&CV_DONE, 1);
    let condvar_ok = CV_OK.load(Ordering::Acquire);

    ONCE_COUNT.store(0, Ordering::Release);
    ONCE_DONE.store(0, Ordering::Release);
    if sched::spawn("once-a", once_worker, Class::Normal).is_none()
        || sched::spawn("once-b", once_worker, Class::Normal).is_none()
    {
        return false;
    }
    wait_until(&ONCE_DONE, 2);
    let once_ok = ONCE_COUNT.load(Ordering::Acquire) == 1 && ONCE.is_completed();

    let lazy = LazyLock::new(|| 42u64);
    let lazy_ok = *lazy == 42;

    let passed = mutex_ok && sem_ok && condvar_ok && once_ok && lazy_ok;
    if passed {
        crate::kprintln!(
            "QTEST: sync ok mutex={} sem=ok condvar=ok once=1 lazy=ok",
            total
        );
    } else {
        crate::kprintln!(
            "QTEST: sync FAILED mutex={} sem={} condvar={} once={} lazy={}",
            total,
            sem_ok,
            condvar_ok,
            ONCE_COUNT.load(Ordering::Acquire),
            lazy_ok
        );
    }
    passed
}

/// Block until `counter` reaches `target`.
fn wait_until(counter: &AtomicU64, target: u64) {
    while counter.load(Ordering::Acquire) < target {
        sched::yield_now();
    }
}
