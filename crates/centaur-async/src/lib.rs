//! A small poll-based async executor for CentaurOS userland.
//!
//! The executor is deliberately minimal and transport-agnostic. A [`Reactor`]
//! submits operations and reports which of them completed; in userland the
//! reactor is the submission/completion ring, and in host tests it is a
//! deterministic mock. All I/O futures in this crate are thin wrappers that
//! submit one operation on their first poll and become ready when the reactor
//! has a completion for it.
//!
//! Timers live in the executor (`TimerQueue`), so a sleep costs no system call
//! and the executor blocks until the earliest deadline or until the reactor
//! reports progress, whichever comes first.
//!
//! Futures are cancellation safe: dropping an [`OpFuture`] before it completes
//! asks the reactor to cancel the operation.
//!
//! Concurrency model: tasks are cooperative and run on one thread. A task that
//! wants true parallelism asks the runtime to spawn it on a kernel thread
//! (`centaurlib::rt::spawn`); the executor itself never creates threads.
//!
//! ```
//! # use centaur_async::*;
//! # struct Mock;
//! # impl Reactor for Mock {
//! #     fn submit(&mut self, _op: Op) -> u64 { 0 }
//! #     fn poll(&mut self, _token: u64) -> Option<i32> { Some(0) }
//! #     fn wait(&mut self, _timeout_ns: Option<u64>) -> usize { 1 }
//! # }
//! let executor = Executor::new(Mock);
//! assert_eq!(executor.block_on(async { 2 + 2 }), 4);
//! ```

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod timer;

pub use timer::TimerQueue;

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell, UnsafeCell};
use core::future::Future;
use core::hint::spin_loop;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

/// One operation that a reactor can execute asynchronously.
///
/// Addresses are raw user virtual addresses. A future keeps the buffer alive
/// until its completion is observed; callers of [`Executor::block_on`] get that
/// guarantee from the future's own lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// No-op.
    Nop,
    /// Read into `address..address + length` from a capability at `offset`.
    Read {
        /// File or VMO capability handle.
        handle: u64,
        /// Byte offset.
        offset: u64,
        /// Destination address.
        address: u64,
        /// Byte count.
        length: u32,
    },
    /// Write `address..address + length` to a capability at `offset`.
    Write {
        /// File or VMO capability handle.
        handle: u64,
        /// Byte offset.
        offset: u64,
        /// Source address.
        address: u64,
        /// Byte count.
        length: u32,
    },
    /// Send one channel message.
    ChannelSend {
        /// Channel endpoint handle.
        handle: u64,
        /// Payload address.
        address: u64,
        /// Payload byte count.
        length: u32,
        /// Address of a `[ChannelHandle]` array (zero for none).
        handles: u64,
        /// Number of handles.
        handle_count: u32,
    },
    /// Receive one channel message.
    ChannelRecv {
        /// Channel endpoint handle.
        handle: u64,
        /// Payload destination.
        address: u64,
        /// Payload capacity.
        length: u32,
        /// Address of a `[u64]` handle destination (zero for none).
        handles: u64,
        /// Handle capacity.
        handle_count: u32,
    },
    /// Sleep for `nanos` nanoseconds.
    Timeout {
        /// Duration.
        nanos: u64,
    },
    /// Wait for a signal object to be set.
    WaitSignal {
        /// Signal handle.
        handle: u64,
        /// Timeout in nanoseconds.
        timeout_ns: u64,
    },
    /// Futex-style wait on a user address.
    FutexWait {
        /// Address to watch.
        address: u64,
        /// Expected value.
        expected: u32,
        /// Timeout in nanoseconds.
        timeout_ns: u64,
    },
    /// Connect a TCP socket to an IPv4 address and port.
    SocketConnect {
        /// Socket capability handle.
        handle: u64,
        /// IPv4 address as a big-endian integer.
        address: u32,
        /// Destination port.
        port: u16,
    },
    /// Accept one connection from a listening socket.
    SocketAccept {
        /// Listener capability handle.
        handle: u64,
    },
    /// Send on a socket.
    SocketSend {
        /// Socket capability handle.
        handle: u64,
        /// Source address.
        address: u64,
        /// Byte count.
        length: u32,
    },
    /// Receive from a socket.
    SocketRecv {
        /// Socket capability handle.
        handle: u64,
        /// Destination address.
        address: u64,
        /// Byte count.
        length: u32,
    },
}

/// The asynchronous backend driven by the executor.
///
/// Implementations must guarantee that `submit` returns a token unique among
/// outstanding operations and that `poll` eventually returns `Some` after the
/// operation completes. [`Reactor::wait`] may block until at least one
/// completion is available.
pub trait Reactor {
    /// Submit one operation and return its completion token.
    fn submit(&mut self, op: Op) -> u64;

    /// Return the completion value for `token`, or `None` while it is pending.
    fn poll(&mut self, token: u64) -> Option<i32>;

    /// Block until at least one completion is available, or until `timeout_ns`
    /// elapses (`None` waits forever). Returns how many completions are readable.
    ///
    /// A reactor must never poll in a loop: the real one waits on the ring's
    /// completion queue, so an idle executor sleeps until work or a deadline.
    fn wait(&mut self, timeout_ns: Option<u64>) -> usize;

    /// Ask the reactor to cancel `token`. The default does nothing.
    ///
    /// Called when a future is dropped before it completed, so an abandoned
    /// operation does not keep a buffer pinned or a slot charged. A reactor may
    /// report `-EALREADY` for an operation that has already started; the
    /// completion is then simply discarded.
    fn cancel(&mut self, token: u64) {
        let _ = token;
    }
}

/// A lock-protected FIFO of woken task ids.
///
/// Wakers are shared with futures, which may be polled from a different thread
/// in the thread-per-task runtime, so the queue is `Send + Sync`.
struct ReadyQueue {
    locked: AtomicBool,
    queue: UnsafeCell<VecDeque<usize>>,
}

// SAFETY: every access to the queue is serialised by `locked`.
unsafe impl Send for ReadyQueue {}
// SAFETY: every access to the queue is serialised by `locked`.
unsafe impl Sync for ReadyQueue {}

impl ReadyQueue {
    fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
            queue: UnsafeCell::new(VecDeque::new()),
        }
    }

    fn lock(&self) -> ReadyGuard<'_> {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.locked.load(Ordering::Relaxed) {
                spin_loop();
            }
        }
        ReadyGuard { queue: self }
    }
}

struct ReadyGuard<'a> {
    queue: &'a ReadyQueue,
}

impl ReadyGuard<'_> {
    fn push(&mut self, task: usize) {
        // SAFETY: the guard holds the queue lock.
        unsafe { &mut *self.queue.queue.get() }.push_back(task);
    }

    fn pop(&mut self) -> Option<usize> {
        // SAFETY: the guard holds the queue lock.
        unsafe { &mut *self.queue.queue.get() }.pop_front()
    }
}

impl Drop for ReadyGuard<'_> {
    fn drop(&mut self) {
        self.queue.locked.store(false, Ordering::Release);
    }
}

/// Shared state behind one task's waker.
struct WakeData {
    ready: Arc<ReadyQueue>,
    task: usize,
}

/// The raw-waker vtable for [`WakeData`].
///
/// The data pointer is an `Arc<WakeData>::into_raw` pointer. `clone` adds a
/// reference, `wake` consumes one, `wake_by_ref` borrows, and `drop` releases.
static WAKE_VTABLE: RawWakerVTable =
    RawWakerVTable::new(wake_clone, wake_consume, wake_by_ref, wake_drop);

unsafe fn wake_clone(pointer: *const ()) -> RawWaker {
    // SAFETY: every data pointer in this vtable came from `Arc::into_raw`.
    unsafe { Arc::increment_strong_count(pointer.cast::<WakeData>()) };
    RawWaker::new(pointer, &WAKE_VTABLE)
}

unsafe fn wake_consume(pointer: *const ()) {
    // SAFETY: every data pointer in this vtable came from `Arc::into_raw`; a
    // non-`by_ref` wake consumes the reference that was handed to the waker.
    let data = unsafe { Arc::from_raw(pointer.cast::<WakeData>()) };
    data.ready.lock().push(data.task);
}

unsafe fn wake_by_ref(pointer: *const ()) {
    // SAFETY: the data pointer is valid for the duration of a `wake_by_ref`.
    let data = unsafe { &*pointer.cast::<WakeData>() };
    data.ready.lock().push(data.task);
}

unsafe fn wake_drop(pointer: *const ()) {
    // SAFETY: the data pointer owns one strong reference.
    drop(unsafe { Arc::from_raw(pointer.cast::<WakeData>()) });
}

fn task_waker(ready: &Arc<ReadyQueue>, task: usize) -> Waker {
    let data = Arc::new(WakeData {
        ready: Arc::clone(ready),
        task,
    });
    let pointer = Arc::into_raw(data).cast::<()>();
    // SAFETY: `pointer` comes from `Arc::into_raw` and the vtable's functions
    // pair with that ownership convention.
    unsafe { Waker::from_raw(RawWaker::new(pointer, &WAKE_VTABLE)) }
}

/// One spawned task.
struct Task {
    future: Pin<Box<dyn Future<Output = ()> + 'static>>,
    waker: Waker,
}

/// The executor's timer state, shared with the sleep futures it hands out.
#[derive(Clone)]
pub struct TimerHandle {
    queue: Rc<RefCell<TimerQueue<Waker>>>,
    clock: Rc<dyn Fn() -> u64>,
}

impl TimerHandle {
    /// Create an empty timer set that reads time from `clock`.
    pub fn new(clock: Rc<dyn Fn() -> u64>) -> Self {
        Self {
            queue: Rc::new(RefCell::new(TimerQueue::new())),
            clock,
        }
    }

    /// The current time in nanoseconds.
    pub fn now(&self) -> u64 {
        (self.clock)()
    }

    /// Arm `waker` at `deadline`.
    fn arm(&self, deadline: u64, waker: &Waker) {
        self.queue.borrow_mut().insert(deadline, waker.clone());
    }

    /// Wake every timer due at the current time. Returns how many fired.
    pub fn fire_due(&self) -> usize {
        let now = self.now();
        let due = self.queue.borrow_mut().pop_due(now);
        let count = due.len();
        for waker in due {
            waker.wake();
        }
        count
    }

    /// The earliest armed deadline, if any.
    pub fn next_deadline(&self) -> Option<u64> {
        self.queue.borrow().next_deadline()
    }

    /// Number of armed timers.
    pub fn len(&self) -> usize {
        self.queue.borrow().len()
    }

    /// Whether no timer is armed.
    pub fn is_empty(&self) -> bool {
        self.queue.borrow().is_empty()
    }
}

/// A sleep driven by the executor's timer queue.
///
/// It submits no ring operation: the executor blocks on the earliest deadline
/// instead, and a process with only timers makes no system calls at all.
pub struct Sleep {
    timers: TimerHandle,
    nanos: u64,
    deadline: Option<u64>,
    armed: bool,
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let deadline = *this
            .deadline
            .get_or_insert_with(|| this.timers.now().saturating_add(this.nanos));
        if this.timers.now() >= deadline {
            return Poll::Ready(());
        }
        if !this.armed {
            this.timers.arm(deadline, context.waker());
            this.armed = true;
        }
        Poll::Pending
    }
}

/// A single-threaded cooperative executor over a [`Reactor`].
pub struct Executor<R: Reactor> {
    reactor: Rc<RefCell<R>>,
    tasks: Rc<RefCell<Vec<Option<Task>>>>,
    ready: Arc<ReadyQueue>,
    next_task: Rc<Cell<usize>>,
    timers: TimerHandle,
}

impl<R: Reactor> Clone for Executor<R> {
    fn clone(&self) -> Self {
        Self {
            reactor: Rc::clone(&self.reactor),
            tasks: Rc::clone(&self.tasks),
            ready: Arc::clone(&self.ready),
            next_task: Rc::clone(&self.next_task),
            timers: self.timers.clone(),
        }
    }
}

impl<R: Reactor> Executor<R> {
    /// Create an executor that drives `reactor`.
    ///
    /// The clock reads zero, so timers never expire. Use
    /// [`Executor::with_clock`] for any executor that hands out sleep futures.
    pub fn new(reactor: R) -> Self {
        Self::from_shared_with_clock(Rc::new(RefCell::new(reactor)), Rc::new(|| 0u64))
    }

    /// Create an executor that drives `reactor` and reads time from `clock`.
    pub fn with_clock(reactor: R, clock: Rc<dyn Fn() -> u64>) -> Self {
        Self::from_shared_with_clock(Rc::new(RefCell::new(reactor)), clock)
    }

    /// Create an executor over an already-shared reactor.
    pub fn from_shared(reactor: Rc<RefCell<R>>) -> Self {
        Self::from_shared_with_clock(reactor, Rc::new(|| 0u64))
    }

    /// Create an executor over a shared reactor and an explicit clock.
    pub fn from_shared_with_clock(reactor: Rc<RefCell<R>>, clock: Rc<dyn Fn() -> u64>) -> Self {
        Self {
            reactor,
            tasks: Rc::new(RefCell::new(Vec::new())),
            ready: Arc::new(ReadyQueue::new()),
            next_task: Rc::new(Cell::new(0)),
            timers: TimerHandle::new(clock),
        }
    }

    /// A handle to the timer queue, for building [`Sleep`] futures.
    pub fn timers(&self) -> TimerHandle {
        self.timers.clone()
    }

    /// Sleep for `nanos` nanoseconds without entering the kernel.
    pub fn sleep(&self, nanos: u64) -> Sleep {
        Sleep {
            timers: self.timers.clone(),
            nanos,
            deadline: None,
            armed: false,
        }
    }

    /// A handle to the reactor, for building I/O futures.
    pub fn reactor(&self) -> Rc<RefCell<R>> {
        Rc::clone(&self.reactor)
    }

    /// Spawn a task. Returns its task id.
    pub fn spawn<F>(&self, future: F) -> usize
    where
        F: Future<Output = ()> + 'static,
    {
        let id = self.next_task.get();
        self.next_task.set(id + 1);
        let waker = task_waker(&self.ready, id);
        let mut tasks = self.tasks.borrow_mut();
        if tasks.len() <= id {
            tasks.resize_with(id + 1, || None);
        }
        tasks[id] = Some(Task {
            future: Box::pin(future),
            waker,
        });
        drop(tasks);
        self.ready.lock().push(id);
        id
    }

    /// Run every currently ready task once. Returns the number polled.
    pub fn run_ready(&self) -> usize {
        let mut polled = 0;
        loop {
            let Some(id) = self.ready.lock().pop() else {
                break;
            };
            let mut tasks = self.tasks.borrow_mut();
            let Some(task) = tasks.get_mut(id).and_then(Option::as_mut) else {
                continue;
            };
            let mut context = Context::from_waker(&task.waker);
            match task.future.as_mut().poll(&mut context) {
                Poll::Ready(()) => {
                    if let Some(slot) = tasks.get_mut(id) {
                        *slot = None;
                    }
                }
                Poll::Pending => {}
            }
            polled += 1;
        }
        polled
    }

    /// Wake every live task. Called after the reactor reports progress.
    fn wake_all(&self) {
        let tasks = self.tasks.borrow();
        for (id, task) in tasks.iter().enumerate() {
            if task.is_some() {
                self.ready.lock().push(id);
            }
        }
    }

    /// Drive `future` to completion, running spawned tasks alongside it.
    ///
    /// The root future is polled directly (so `block_on` does not require a
    /// `'static` future). When it is pending, every ready task runs once; when
    /// nothing is ready the executor blocks in [`Reactor::wait`] and then wakes
    /// every task so the ones whose operations completed can observe it.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let mut future = core::pin::pin!(future);
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        let mut output = None;
        loop {
            let mut progress = false;
            if output.is_none() {
                if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
                    output = Some(value);
                    progress = true;
                }
            }
            if self.run_ready() > 0 {
                progress = true;
            }
            if self.timers.fire_due() > 0 {
                progress = true;
            }
            if let Some(value) = output.take() {
                if !self.has_live_tasks() && self.timers.is_empty() {
                    return value;
                }
                output = Some(value);
            }
            if progress {
                continue;
            }
            // Nothing is runnable: block until the reactor completes an
            // operation or the earliest timer is due.
            let now = self.timers.now();
            let timeout = self
                .timers
                .next_deadline()
                .map(|deadline| deadline.saturating_sub(now));
            let completed = self.reactor.borrow_mut().wait(timeout);
            if completed > 0 {
                self.wake_all();
            }
        }
    }

    /// Whether any spawned task is still alive.
    fn has_live_tasks(&self) -> bool {
        self.tasks.borrow().iter().any(Option::is_some)
    }
}

static NOOP_VTABLE: RawWakerVTable = RawWakerVTable::new(
    |_| RawWaker::new(core::ptr::null(), &NOOP_VTABLE),
    |_| {},
    |_| {},
    |_| {},
);

/// A waker that never schedules anything.
///
/// The root future in [`Executor::block_on`] is polled directly after every
/// reactor wakeup, so it does not need a real wake channel.
fn noop_waker() -> Waker {
    // SAFETY: the vtable's functions do not dereference the null data pointer.
    unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &NOOP_VTABLE)) }
}

/// A future that submits one [`Op`] and waits for its completion.
///
/// The output is the raw completion value: a non-negative payload or a negative
/// errno.
pub struct OpFuture<R: Reactor> {
    reactor: Rc<RefCell<R>>,
    op: Option<Op>,
    token: Option<u64>,
    done: bool,
}

impl<R: Reactor> OpFuture<R> {
    /// Build a future for `op` on `reactor`.
    pub fn new(reactor: Rc<RefCell<R>>, op: Op) -> Self {
        Self {
            reactor,
            op: Some(op),
            token: None,
            done: false,
        }
    }
}

impl<R: Reactor> Drop for OpFuture<R> {
    fn drop(&mut self) {
        // A future dropped before it completed leaves its operation behind:
        // cancel it so the reactor releases the buffer and the slot. If the
        // reactor is busy (a drop from inside a poll), the operation simply
        // completes and its result is discarded.
        let (Some(token), false) = (self.token, self.done) else {
            return;
        };
        if let Ok(mut reactor) = self.reactor.try_borrow_mut() {
            reactor.cancel(token);
        }
    }
}

impl<R: Reactor> Future for OpFuture<R> {
    type Output = i32;

    fn poll(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<i32> {
        let this = self.get_mut();
        if let Some(op) = this.op.take() {
            this.token = Some(this.reactor.borrow_mut().submit(op));
            return Poll::Pending;
        }
        let token = this.token.unwrap_or(0);
        match this.reactor.borrow_mut().poll(token) {
            Some(result) => {
                this.done = true;
                Poll::Ready(result)
            }
            None => Poll::Pending,
        }
    }
}

/// Build an [`OpFuture`] for `op`.
pub fn op<R: Reactor>(reactor: Rc<RefCell<R>>, op: Op) -> OpFuture<R> {
    OpFuture::new(reactor, op)
}

/// Poll `future` once with a waker that does nothing.
///
/// The executor polls the root future directly after every reactor wakeup, so a
/// manual poll needs no waker. This is what a caller uses to submit an operation
/// without driving it to completion, for example to test cancellation.
pub fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    let waker = noop_waker();
    let mut context = Context::from_waker(&waker);
    future.poll(&mut context)
}

/// Await a ring timeout.
pub async fn sleep<R: Reactor>(reactor: Rc<RefCell<R>>, nanos: u64) -> i32 {
    op(reactor, Op::Timeout { nanos }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic mock ring.
    ///
    /// Submissions are queued with an optional "ready after N waits" counter.
    /// `wait` advances the clock, completes the earliest op whose time came,
    /// and writes the bytes a read asks for.
    #[derive(Default)]
    struct Mock {
        next_token: u64,
        outstanding: Vec<(u64, Op, u64, u64)>, // token, op, duration, submit seq
        completed: Vec<(u64, i32)>,
        clock: u64,
        submitted: Vec<Op>,
        writes: Vec<Vec<u8>>,
        sent: Vec<Vec<u8>>,
        inbox: VecDeque<Vec<u8>>,
        reads: Vec<Vec<u8>>,
        cancelled: Vec<u64>,
    }

    impl Mock {
        fn complete_all(&mut self) {
            let mut ready: Vec<(u64, Op)> = Vec::new();
            self.outstanding.retain(|(token, op, duration, _)| {
                if *duration <= self.clock {
                    ready.push((*token, *op));
                    false
                } else {
                    true
                }
            });
            for (token, op) in ready {
                let result = self.execute(op);
                self.completed.push((token, result));
            }
        }

        fn execute(&mut self, op: Op) -> i32 {
            match op {
                Op::Nop => 0,
                Op::Read {
                    offset,
                    address,
                    length,
                    ..
                } => {
                    let data = self.reads.first().cloned().unwrap_or_default();
                    let available = data.len().saturating_sub(offset as usize);
                    let count = available.min(length as usize);
                    // SAFETY: tests pass a live buffer of at least `length`.
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            data.as_ptr().add(offset as usize),
                            address as *mut u8,
                            count,
                        );
                    }
                    count as i32
                }
                Op::Write {
                    address, length, ..
                } => {
                    // SAFETY: tests pass a live buffer of `length` bytes.
                    let bytes = unsafe {
                        core::slice::from_raw_parts(address as *const u8, length as usize)
                    };
                    self.writes.push(bytes.to_vec());
                    length as i32
                }
                Op::ChannelSend {
                    address, length, ..
                } => {
                    // SAFETY: tests pass a live buffer of `length` bytes.
                    let bytes = unsafe {
                        core::slice::from_raw_parts(address as *const u8, length as usize)
                    };
                    self.sent.push(bytes.to_vec());
                    length as i32
                }
                Op::ChannelRecv {
                    address, length, ..
                } => match self.inbox.pop_front() {
                    Some(message) => {
                        let count = message.len().min(length as usize);
                        // SAFETY: tests pass a live buffer of `length` bytes.
                        unsafe {
                            core::ptr::copy_nonoverlapping(
                                message.as_ptr(),
                                address as *mut u8,
                                count,
                            );
                        }
                        count as i32
                    }
                    None => -11,
                },
                Op::Timeout { .. } => 0,
                Op::WaitSignal { .. } => 0,
                Op::FutexWait { .. } => 0,
                Op::SocketConnect { .. } => 0,
                Op::SocketAccept { .. } => 0,
                Op::SocketSend { .. } => 0,
                Op::SocketRecv { .. } => 0,
            }
        }
    }

    impl Reactor for Mock {
        fn submit(&mut self, op: Op) -> u64 {
            let token = self.next_token;
            self.next_token += 1;
            let duration = match op {
                Op::Timeout { nanos } => nanos,
                _ => 0,
            };
            self.submitted.push(op);
            self.outstanding
                .push((token, op, self.clock + duration, token));
            self.complete_all();
            token
        }

        fn poll(&mut self, token: u64) -> Option<i32> {
            let index = self.completed.iter().position(|(t, _)| *t == token)?;
            Some(self.completed.remove(index).1)
        }

        fn cancel(&mut self, token: u64) {
            self.cancelled.push(token);
        }

        fn wait(&mut self, timeout_ns: Option<u64>) -> usize {
            // The mock only ever has timer-driven operations: jump the clock to
            // the earliest deadline, but never past an explicit timeout.
            let earliest = self
                .outstanding
                .iter()
                .map(|(_, _, duration, _)| *duration)
                .min();
            let Some(time) = earliest else {
                // Nothing outstanding: an explicit timeout advances the clock.
                if let Some(timeout) = timeout_ns {
                    self.clock = self.clock.saturating_add(timeout);
                }
                return 0;
            };
            let limit = timeout_ns.map_or(u64::MAX, |timeout| self.clock.saturating_add(timeout));
            self.clock = time.min(limit);
            self.complete_all();
            usize::from(time <= limit)
        }
    }

    #[derive(Clone)]
    struct Recorder(std::rc::Rc<std::cell::RefCell<Vec<u64>>>);
    impl Recorder {
        fn new() -> Self {
            Self(std::rc::Rc::new(std::cell::RefCell::new(Vec::new())))
        }
    }

    #[test]
    fn block_on_returns_the_output() {
        let executor = Executor::new(Mock::default());
        assert_eq!(executor.block_on(async { 2 + 2 }), 4);
    }

    #[test]
    fn spawned_tasks_run_to_completion() {
        let executor = Executor::new(Mock::default());
        let counter = std::rc::Rc::new(std::cell::Cell::new(0));
        for _ in 0..5 {
            let counter = std::rc::Rc::clone(&counter);
            executor.spawn(async move {
                counter.set(counter.get() + 1);
            });
        }
        executor.block_on(async {});
        assert_eq!(counter.get(), 5);
    }

    #[test]
    fn timers_complete_in_deadline_order() {
        let executor = Executor::new(Mock::default());
        let order = Recorder::new();
        let reactor = executor.reactor();
        // All three timers are submitted before any completion is observed.
        for nanos in [30, 10, 20] {
            let order = order.clone();
            let reactor = Rc::clone(&reactor);
            executor.spawn(async move {
                super::sleep(reactor, nanos).await;
                order.0.borrow_mut().push(nanos);
            });
        }
        executor.block_on(async {});
        assert_eq!(*order.0.borrow(), std::vec![10, 20, 30]);
        let reactor = executor.reactor();
        let submitted = reactor.borrow().submitted.len();
        assert_eq!(submitted, 3);
    }

    #[test]
    fn concurrent_reads_fill_their_buffers() {
        let mut mock = Mock::default();
        mock.reads.push(b"hello centaur".to_vec());
        let executor = Executor::new(mock);
        let reactor = executor.reactor();
        let (first_len, second_len, first, second) = executor.block_on(async {
            let mut first = [0u8; 5];
            let mut second = [0u8; 7];
            let first_len = op(
                Rc::clone(&reactor),
                Op::Read {
                    handle: 1,
                    offset: 0,
                    address: first.as_mut_ptr() as u64,
                    length: 5,
                },
            )
            .await;
            let second_len = op(
                Rc::clone(&reactor),
                Op::Read {
                    handle: 1,
                    offset: 6,
                    address: second.as_mut_ptr() as u64,
                    length: 7,
                },
            )
            .await;
            (first_len, second_len, first, second)
        });
        assert_eq!((first_len, second_len), (5, 7));
        assert_eq!(&first, b"hello");
        assert_eq!(&second, b"centaur");
    }

    #[test]
    fn channel_send_and_recv_round_trip() {
        let mut mock = Mock::default();
        mock.inbox.push_back(b"pong".to_vec());
        let executor = Executor::new(mock);
        let reactor = executor.reactor();
        let (sent, received, buffer) = executor.block_on(async {
            let payload = *b"ping";
            let sent = op(
                Rc::clone(&reactor),
                Op::ChannelSend {
                    handle: 1,
                    address: payload.as_ptr() as u64,
                    length: 4,
                    handles: 0,
                    handle_count: 0,
                },
            )
            .await;
            let mut buffer = [0u8; 16];
            let received = op(
                Rc::clone(&reactor),
                Op::ChannelRecv {
                    handle: 1,
                    address: buffer.as_mut_ptr() as u64,
                    length: buffer.len() as u32,
                    handles: 0,
                    handle_count: 0,
                },
            )
            .await;
            (sent, received, buffer)
        });
        assert_eq!(sent, 4);
        assert_eq!(received, 4);
        assert_eq!(&buffer[..4], b"pong");
        let reactor = executor.reactor();
        let mock = reactor.borrow();
        assert_eq!(mock.sent, std::vec![b"ping".to_vec()]);
    }

    #[test]
    fn many_waiters_do_not_lose_wakes() {
        let executor = Executor::new(Mock::default());
        let counter = std::rc::Rc::new(std::cell::Cell::new(0));
        let reactor = executor.reactor();
        for nanos in [60, 20, 40, 10, 50, 30] {
            let counter = std::rc::Rc::clone(&counter);
            let reactor = Rc::clone(&reactor);
            executor.spawn(async move {
                super::sleep(reactor, nanos).await;
                counter.set(counter.get() + 1);
            });
        }
        executor.block_on(async {});
        assert_eq!(counter.get(), 6);
    }

    /// A reactor that never completes anything; only the timer wheel advances.
    #[derive(Default)]
    struct TimerReactor {
        clock: std::rc::Rc<std::cell::Cell<u64>>,
        waits: std::rc::Rc<std::cell::RefCell<std::vec::Vec<Option<u64>>>>,
    }

    impl Reactor for TimerReactor {
        fn submit(&mut self, _op: Op) -> u64 {
            0
        }

        fn poll(&mut self, _token: u64) -> Option<i32> {
            None
        }

        fn wait(&mut self, timeout_ns: Option<u64>) -> usize {
            self.waits.borrow_mut().push(timeout_ns);
            if let Some(timeout) = timeout_ns {
                // The executor asked to sleep for exactly this long.
                self.clock.set(self.clock.get().saturating_add(timeout));
            }
            0
        }
    }

    #[test]
    fn executor_timers_expire_in_order_without_ring_operations() {
        let clock = std::rc::Rc::new(std::cell::Cell::new(0u64));
        let waits = std::rc::Rc::new(std::cell::RefCell::new(std::vec::Vec::new()));
        let reactor = TimerReactor {
            clock: std::rc::Rc::clone(&clock),
            waits: std::rc::Rc::clone(&waits),
        };
        let clock_for_executor = {
            let clock = std::rc::Rc::clone(&clock);
            std::rc::Rc::new(move || clock.get()) as std::rc::Rc<dyn Fn() -> u64>
        };
        let executor = Executor::with_clock(reactor, clock_for_executor);
        let first = executor.sleep(500);
        let second = executor.sleep(120);
        executor.block_on(async move {
            first.await;
            second.await;
        });
        assert_eq!(clock.get(), 620);
        // One reactor wait per deadline, each carrying the exact timeout.
        assert_eq!(&*waits.borrow(), &[Some(500), Some(120)]);
    }

    #[test]
    fn the_earliest_timer_wins_over_a_later_one() {
        let clock = std::rc::Rc::new(std::cell::Cell::new(0u64));
        let waits = std::rc::Rc::new(std::cell::RefCell::new(std::vec::Vec::new()));
        let reactor = TimerReactor {
            clock: std::rc::Rc::clone(&clock),
            waits: std::rc::Rc::clone(&waits),
        };
        let clock_for_executor = {
            let clock = std::rc::Rc::clone(&clock);
            std::rc::Rc::new(move || clock.get()) as std::rc::Rc<dyn Fn() -> u64>
        };
        let executor = Executor::with_clock(reactor, clock_for_executor);
        let order = std::rc::Rc::new(std::cell::RefCell::new(std::vec::Vec::new()));
        let long = executor.sleep(90);
        let short = executor.sleep(10);
        let first_order = std::rc::Rc::clone(&order);
        let second_order = std::rc::Rc::clone(&order);
        executor.spawn(async move {
            long.await;
            first_order.borrow_mut().push("long");
        });
        executor.spawn(async move {
            short.await;
            second_order.borrow_mut().push("short");
        });
        executor.block_on(async {});
        assert_eq!(&*order.borrow(), &["short", "long"]);
    }

    /// A reactor that leaves every operation pending.
    #[derive(Default)]
    struct PendingReactor {
        next: u64,
        cancelled: std::vec::Vec<u64>,
    }

    impl Reactor for PendingReactor {
        fn submit(&mut self, _op: Op) -> u64 {
            self.next += 1;
            self.next
        }

        fn poll(&mut self, _token: u64) -> Option<i32> {
            None
        }

        fn wait(&mut self, _timeout_ns: Option<u64>) -> usize {
            0
        }

        fn cancel(&mut self, token: u64) {
            self.cancelled.push(token);
        }
    }

    #[test]
    fn dropping_a_pending_future_cancels_the_operation() {
        let reactor = std::rc::Rc::new(std::cell::RefCell::new(PendingReactor::default()));
        {
            let future = op(std::rc::Rc::clone(&reactor), Op::Nop);
            let mut future = core::pin::pin!(future);
            let waker = super::noop_waker();
            let mut context = core::task::Context::from_waker(&waker);
            assert!(future.as_mut().poll(&mut context).is_pending());
        }
        assert_eq!(reactor.borrow().cancelled, std::vec![1]);
    }

    #[test]
    fn a_completed_future_is_not_cancelled() {
        let reactor = std::rc::Rc::new(std::cell::RefCell::new(Mock::default()));
        {
            let future = op(std::rc::Rc::clone(&reactor), Op::Nop);
            let mut future = core::pin::pin!(future);
            let waker = super::noop_waker();
            let mut context = core::task::Context::from_waker(&waker);
            assert_eq!(
                future.as_mut().poll(&mut context),
                core::task::Poll::Pending
            );
            assert!(matches!(
                future.as_mut().poll(&mut context),
                core::task::Poll::Ready(0)
            ));
        }
        assert!(reactor.borrow().cancelled.is_empty());
    }
}
