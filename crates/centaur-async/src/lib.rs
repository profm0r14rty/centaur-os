//! A small poll-based async executor for CentaurOS userland.
//!
//! The executor is deliberately minimal and transport-agnostic. A [`Reactor`]
//! submits operations and reports which of them completed; in userland the
//! reactor is the submission/completion ring, and in host tests it is a
//! deterministic mock. All I/O futures in this crate are thin wrappers that
//! submit one operation on their first poll and become ready when the reactor
//! has a completion for it.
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
//! #     fn wait(&mut self) -> usize { 1 }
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

    /// Block until at least one completion is available; return how many are.
    fn wait(&mut self) -> usize;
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

/// A single-threaded cooperative executor over a [`Reactor`].
pub struct Executor<R: Reactor> {
    reactor: Rc<RefCell<R>>,
    tasks: Rc<RefCell<Vec<Option<Task>>>>,
    ready: Arc<ReadyQueue>,
    next_task: Rc<Cell<usize>>,
}

impl<R: Reactor> Clone for Executor<R> {
    fn clone(&self) -> Self {
        Self {
            reactor: Rc::clone(&self.reactor),
            tasks: Rc::clone(&self.tasks),
            ready: Arc::clone(&self.ready),
            next_task: Rc::clone(&self.next_task),
        }
    }
}

impl<R: Reactor> Executor<R> {
    /// Create an executor that drives `reactor`.
    pub fn new(reactor: R) -> Self {
        Self {
            reactor: Rc::new(RefCell::new(reactor)),
            tasks: Rc::new(RefCell::new(Vec::new())),
            ready: Arc::new(ReadyQueue::new()),
            next_task: Rc::new(Cell::new(0)),
        }
    }

    /// Create an executor over an already-shared reactor.
    pub fn from_shared(reactor: Rc<RefCell<R>>) -> Self {
        Self {
            reactor,
            tasks: Rc::new(RefCell::new(Vec::new())),
            ready: Arc::new(ReadyQueue::new()),
            next_task: Rc::new(Cell::new(0)),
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
            if output.is_none() {
                if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
                    output = Some(value);
                }
            }
            let polled = self.run_ready();
            if let Some(value) = output.take() {
                if !self.has_live_tasks() {
                    return value;
                }
                output = Some(value);
            }
            if polled == 0 {
                self.reactor.borrow_mut().wait();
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
}

impl<R: Reactor> OpFuture<R> {
    /// Build a future for `op` on `reactor`.
    pub fn new(reactor: Rc<RefCell<R>>, op: Op) -> Self {
        Self {
            reactor,
            op: Some(op),
            token: None,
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
            Some(result) => Poll::Ready(result),
            None => Poll::Pending,
        }
    }
}

/// Build an [`OpFuture`] for `op`.
pub fn op<R: Reactor>(reactor: Rc<RefCell<R>>, op: Op) -> OpFuture<R> {
    OpFuture::new(reactor, op)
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

        fn wait(&mut self) -> usize {
            let earliest = self
                .outstanding
                .iter()
                .map(|(_, _, duration, _)| *duration)
                .min();
            match earliest {
                Some(time) => {
                    self.clock = time;
                    self.complete_all();
                    1
                }
                None => 0,
            }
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
}
