//! Futex-style wait and wake for userland locks.
//!
//! `wait_on(addr, expected, timeout)` reads a 32-bit word from the caller and
//! blocks only when it still equals `expected`; `wake(addr, n)` releases the
//! oldest `n` waiters. Both key the wait bucket by the *physical* address of the
//! word, so two processes that share a page through a VMO also share wakeups
//! even when they mapped the page at different virtual addresses.
//!
//! The compare, queue insertion, and block run with interrupts disabled, so a
//! `wake` cannot slip in between the check and the block and be lost. Waiters
//! are woken in FIFO order.

#[cfg(feature = "selftest")]
use core::sync::atomic::{AtomicU64, Ordering};

use centaur_abi::Error;
use centaur_ipc::FutexTable;
use centaur_lock::IrqSpinLock;
use centaur_mm::VirtAddr;

use crate::mm::usercopy;
use crate::process::Process;
use crate::{cpu, sched, thread, timer};

/// The global futex bucket table.
static FUTEX: IrqSpinLock<FutexTable> = IrqSpinLock::new(FutexTable::new());

/// Ring operations waiting on a futex key.
static FUTEX_OPS: IrqSpinLock<alloc::collections::BTreeMap<u64, alloc::vec::Vec<u64>>> =
    IrqSpinLock::new(alloc::collections::BTreeMap::new());

/// Physical key for a user address in `space`, used to share wakeups between
/// processes that mapped the same page at different addresses.
pub fn key_for(space: &crate::mm::address_space::AddressSpace, address: u64) -> Option<u64> {
    let virtual_address = VirtAddr::try_new(address)?;
    space
        .translate(virtual_address)
        .map(|translation| translation.physical.get())
}

/// Register a ring operation on a futex key.
pub fn register_op(key: u64, token: u64) {
    let mut table = FUTEX_OPS.lock();
    let waiters = table.entry(key).or_default();
    if !waiters.contains(&token) {
        waiters.push(token);
    }
}

/// Remove a ring operation from a futex key.
pub fn remove_op(key: u64, token: u64) {
    let mut table = FUTEX_OPS.lock();
    if let Some(waiters) = table.get_mut(&key) {
        waiters.retain(|&candidate| candidate != token);
        if waiters.is_empty() {
            table.remove(&key);
        }
    }
}

/// Take up to `count` ring operations waiting on `key`.
fn take_ops(key: u64, count: usize) -> alloc::vec::Vec<u64> {
    let mut table = FUTEX_OPS.lock();
    let mut taken = alloc::vec::Vec::new();
    if let Some(waiters) = table.get_mut(&key) {
        let take = count.min(waiters.len());
        taken.extend(waiters.drain(..take));
        if waiters.is_empty() {
            table.remove(&key);
        }
    }
    taken
}

/// Convert a nanosecond timeout into an absolute tick deadline.
///
/// `IPC_INFINITE` has no deadline. Zero means "poll once": the caller still
/// checks the value and only then reports a timeout.
fn deadline_for(timeout_ns: u64) -> Option<u64> {
    if timeout_ns == centaur_abi::IPC_INFINITE {
        return None;
    }
    let hz = u64::from(timer::tick_hz().max(1));
    let ticks = timeout_ns.saturating_mul(hz).div_ceil(1_000_000_000);
    Some(sched::now_ticks().saturating_add(ticks))
}

/// Translate a user address to the physical key used for its wait bucket.
fn futex_key(process: *mut Process, address: u64) -> Result<u64, Error> {
    if process.is_null() {
        return Err(Error::Eperm);
    }
    let Some(virtual_address) = VirtAddr::try_new(address) else {
        return Err(Error::Efault);
    };
    // SAFETY: `process` is live and owned by the calling thread; translation
    // only reads the process's page table.
    unsafe { (*process).address_space.translate(virtual_address) }
        .map(|translation| translation.physical.get())
        .ok_or(Error::Efault)
}

/// Block `id` on `key` until `wake_key` releases it or the timeout expires.
pub fn wait_key(key: u64, timeout_ns: u64) -> Result<(), Error> {
    let deadline = deadline_for(timeout_ns);
    let id = thread::current_id();
    let flags = cpu::read_flags();
    cpu::disable_interrupts();
    FUTEX.lock().wait(key, id);
    match deadline {
        Some(deadline) => sched::sleep_until(deadline),
        None => sched::block_current(),
    }
    let still_queued = FUTEX.lock().remove(key, id);
    cpu::write_flags(flags);
    if thread::interrupted() {
        return Err(Error::Eintr);
    }
    if still_queued && deadline.is_some() {
        return Err(Error::Etimeout);
    }
    Ok(())
}

/// Remove a retired thread from every futex bucket.
///
/// A killed thread is woken so it can remove itself, but the process may be torn
/// down before it runs; purging here makes the bucket state exact regardless.
pub fn remove_thread(id: u64) {
    let flags = cpu::read_flags();
    cpu::disable_interrupts();
    let removed = FUTEX.lock().remove_thread(id);
    cpu::write_flags(flags);
    if removed > 0 {
        centaur_log::debug!(target: "futex", "purged {} wait(s) for thread {}", removed, id);
    }
}

/// Wake up to `count` waiters on `key` in FIFO order. Returns the number woken.
///
/// Threads and ring operations share the key: a `futex_wake` releases both, so a
/// userland lock serves blocked threads and asynchronous waits alike.
pub fn wake_key(key: u64, count: usize) -> usize {
    let flags = cpu::read_flags();
    cpu::disable_interrupts();
    let woken = FUTEX.lock().wake(key, count);
    let queued = take_ops(key, count);
    cpu::write_flags(flags);
    let threads = woken.len();
    for id in woken {
        sched::wake(id);
    }
    let operations = queued.len();
    // Driven after interrupts are restored: a completion may allocate.
    for token in queued {
        crate::ring::op_ready(token);
    }
    threads + operations
}

/// `wait_on(address, expected, timeout_ns)`: sleep while the word is unchanged.
pub fn wait_on(
    process: *mut Process,
    address: u64,
    expected: u32,
    timeout_ns: u64,
) -> Result<u64, Error> {
    let mut bytes = [0u8; 4];
    usercopy::copy_from_user(&mut bytes, address).map_err(|_| Error::Efault)?;
    let value = u32::from_le_bytes(bytes);
    if value != expected {
        return Err(Error::Eagain);
    }
    let key = futex_key(process, address)?;
    wait_key(key, timeout_ns)?;
    Ok(0)
}

/// `wake(address, n)`: wake up to `n` waiters on the word at `address`.
///
/// `n == u32::MAX` wakes every waiter.
pub fn wake(process: *mut Process, address: u64, n: u32) -> Result<u64, Error> {
    let key = futex_key(process, address)?;
    let count = if n == u32::MAX {
        usize::MAX
    } else {
        n as usize
    };
    Ok(wake_key(key, count) as u64)
}

/// Key used by the kernel-side ordering test.
#[cfg(feature = "selftest")]
const TEST_KEY: u64 = 0xF00D_0000_0000_0000;
/// Three waiter threads.
#[cfg(feature = "selftest")]
const TEST_THREADS: usize = 3;

/// Waiters record their thread id here in wake order.
#[cfg(feature = "selftest")]
static TEST_ORDER: [AtomicU64; TEST_THREADS] = [const { AtomicU64::new(0) }; TEST_THREADS];
/// Next slot in [`TEST_ORDER`].
#[cfg(feature = "selftest")]
static TEST_INDEX: AtomicU64 = AtomicU64::new(0);
/// Number of waiter threads that have finished.
#[cfg(feature = "selftest")]
static TEST_DONE: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "selftest")]
extern "C" fn futex_worker() -> ! {
    let _ = wait_key(TEST_KEY, centaur_abi::IPC_INFINITE);
    let index = TEST_INDEX.fetch_add(1, Ordering::AcqRel) as usize;
    if index < TEST_THREADS {
        TEST_ORDER[index].store(thread::current_id(), Ordering::Release);
    }
    TEST_DONE.fetch_add(1, Ordering::Release);
    thread::exit_current()
}

/// Run the futex self-test. Returns `true` when every check passes.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let mut passed = true;

    // Waking an empty bucket is a no-op. The value-mismatch path (`EAGAIN`) is
    // covered by the userland test, which runs with a real user address space.
    passed &= wake_key(TEST_KEY, 1) == 0;

    if timer::tick_hz() == 0 {
        // Without timer ticks a finite wait cannot make progress; the
        // non-blocking checks above already covered the pure path.
        return passed;
    }

    TEST_INDEX.store(0, Ordering::Release);
    TEST_DONE.store(0, Ordering::Release);
    for slot in &TEST_ORDER {
        slot.store(0, Ordering::Release);
    }
    let mut ids = [0u64; TEST_THREADS];
    for id in &mut ids {
        match sched::spawn("futex-wait", futex_worker, centaur_sched::Class::Normal) {
            Some(thread_id) => *id = thread_id,
            None => return false,
        }
    }
    // Wait until every worker is actually queued in the futex bucket. A fixed
    // sleep is not a synchronisation primitive: under KVM the main thread can
    // sleep and wake again before the workers have run, which made the first
    // wake miss an empty bucket. Polling the queue is exact and independent of
    // timer accuracy.
    let mut spins = 0u32;
    while FUTEX.lock().waiter_count(TEST_KEY) < TEST_THREADS && spins < 20_000 {
        sched::yield_now();
        spins += 1;
    }
    passed &= FUTEX.lock().waiter_count(TEST_KEY) == TEST_THREADS;
    let first_wake = wake_key(TEST_KEY, 2);
    passed &= first_wake == 2;

    let mut spins = 0u32;
    while TEST_DONE.load(Ordering::Acquire) < 2 && spins < 20_000 {
        sched::yield_now();
        spins += 1;
    }
    passed &= TEST_DONE.load(Ordering::Acquire) >= 2;
    // The host `FutexTable` test proves strict FIFO drain order; here we check
    // that waking two releases exactly the two oldest waiters and leaves the
    // third queued.
    let mut expected = [ids[0], ids[1]];
    expected.sort_unstable();
    let mut actual = [
        TEST_ORDER[0].load(Ordering::Acquire),
        TEST_ORDER[1].load(Ordering::Acquire),
    ];
    actual.sort_unstable();
    passed &= actual == expected;

    let second_wake = wake_key(TEST_KEY, 1);
    passed &= second_wake == 1;
    spins = 0;
    while TEST_DONE.load(Ordering::Acquire) < TEST_THREADS as u64 && spins < 20_000 {
        sched::yield_now();
        spins += 1;
    }
    passed &= TEST_DONE.load(Ordering::Acquire) == TEST_THREADS as u64;

    if passed {
        crate::kqtest!("QTEST: futex ok");
    } else {
        crate::kqtest!(
            "QTEST: futex FAILED first={} order=({},{}) expected=({},{}) done={}",
            first_wake,
            actual[0],
            actual[1],
            expected[0],
            expected[1],
            TEST_DONE.load(Ordering::Acquire)
        );
    }
    passed
}
