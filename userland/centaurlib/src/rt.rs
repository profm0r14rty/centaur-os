//! The async runtime: a ring-backed [`centaur_async::Executor`] plus helpers.
//!
//! Each [`Runtime`] owns one ring. `block_on` drives the executor on the calling
//! thread. [`spawn_thread`] runs a task on its own kernel thread with its own
//! runtime, which gives real concurrency for blocking ring operations such as
//! timeouts and channel receives.
//!
//! Futures built here are `'static` and own their reactor handle, so they can be
//! moved between the executor and the thread trampoline safely.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::future::Future;

use centaur_abi::ChannelHandle;
use centaur_async::{Executor, Op, OpFuture};

use crate::error::Result;
use crate::ring::{completion, Ring};
use crate::sync::SpinLock;
use crate::{sys, thread};

/// A ring-backed runtime.
#[derive(Clone)]
pub struct Runtime {
    reactor: Rc<RefCell<Ring>>,
    executor: Executor<Ring>,
}

impl Runtime {
    /// Create a runtime with a fresh ring.
    pub fn new() -> Result<Self> {
        let ring = Ring::create(64, 128)?;
        let reactor = Rc::new(RefCell::new(ring));
        // Timers live in the executor, so a sleep makes no system call until the
        // executor blocks; the clock is read once per wakeup.
        let executor = Executor::from_shared_with_clock(Rc::clone(&reactor), Rc::new(now_ns));
        Ok(Self { reactor, executor })
    }

    /// Drive `future` to completion on this thread.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.executor.block_on(future)
    }

    /// Spawn a cooperative task on this runtime.
    ///
    /// The task runs while `block_on` is driving the executor and must be
    /// finite; `block_on` returns once the root future and every spawned task
    /// have finished.
    pub fn spawn_task<F>(&self, future: F) -> usize
    where
        F: Future<Output = ()> + 'static,
    {
        self.executor.spawn(future)
    }

    /// Build a raw operation future.
    pub fn op(&self, op: Op) -> OpFuture<Ring> {
        centaur_async::op(Rc::clone(&self.reactor), op)
    }

    /// Sleep for `nanos` nanoseconds.
    ///
    /// The executor's timer wheel drives this: it submits no ring operation and
    /// makes no system call until the executor has to block.
    pub fn sleep(&self, nanos: u64) -> impl Future<Output = Result<()>> + 'static {
        let sleep = self.executor.sleep(nanos);
        async move {
            sleep.await;
            Ok(())
        }
    }

    /// Read from a file or VMO capability at `offset`.
    pub fn read<'a>(
        &self,
        handle: u64,
        offset: u64,
        buffer: &'a mut [u8],
    ) -> impl Future<Output = Result<usize>> + 'a {
        let operation = self.op(Op::Read {
            handle,
            offset,
            address: buffer.as_mut_ptr() as u64,
            length: buffer.len() as u32,
        });
        async move {
            // Keep the buffer borrowed until the operation completes.
            let _borrow = buffer;
            completion(operation.await)
        }
    }

    /// Write to a file or VMO capability at `offset`.
    pub fn write<'a>(
        &self,
        handle: u64,
        offset: u64,
        buffer: &'a [u8],
    ) -> impl Future<Output = Result<usize>> + 'a {
        let operation = self.op(Op::Write {
            handle,
            offset,
            address: buffer.as_ptr() as u64,
            length: buffer.len() as u32,
        });
        async move {
            let _borrow = buffer;
            completion(operation.await)
        }
    }

    /// Send one channel message with optional handle transfers.
    pub fn channel_send<'a>(
        &self,
        handle: u64,
        data: &'a [u8],
        handles: &'a [ChannelHandle],
    ) -> impl Future<Output = Result<usize>> + 'a {
        let operation = self.op(Op::ChannelSend {
            handle,
            address: data.as_ptr() as u64,
            length: data.len() as u32,
            handles: handles.as_ptr() as u64,
            handle_count: handles.len() as u32,
        });
        async move {
            let _borrow = (data, handles);
            completion(operation.await)
        }
    }

    /// Receive one channel message.
    pub fn channel_recv<'a>(
        &self,
        handle: u64,
        data: &'a mut [u8],
        handles: &'a mut [u64],
    ) -> impl Future<Output = Result<usize>> + 'a {
        let operation = self.op(Op::ChannelRecv {
            handle,
            address: data.as_mut_ptr() as u64,
            length: data.len() as u32,
            handles: handles.as_mut_ptr() as u64,
            handle_count: handles.len() as u32,
        });
        async move {
            let _borrow = (data, handles);
            completion(operation.await)
        }
    }

    /// Connect a socket to an IPv4 address and port.
    pub fn socket_connect(
        &self,
        handle: u64,
        address: u32,
        port: u16,
    ) -> impl Future<Output = Result<()>> + 'static {
        let operation = self.op(Op::SocketConnect {
            handle,
            address,
            port,
        });
        async move {
            completion(operation.await)?;
            Ok(())
        }
    }

    /// Accept one connection and return its new socket handle.
    pub fn socket_accept(&self, handle: u64) -> impl Future<Output = Result<u64>> + 'static {
        let operation = self.op(Op::SocketAccept { handle });
        async move { completion(operation.await).map(|value| value as u64) }
    }

    /// Send `data` on a connected socket.
    pub fn socket_send<'a>(
        &self,
        handle: u64,
        data: &'a [u8],
    ) -> impl Future<Output = Result<usize>> + 'a {
        let operation = self.op(Op::SocketSend {
            handle,
            address: data.as_ptr() as u64,
            length: data.len() as u32,
        });
        async move {
            let _borrow = data;
            completion(operation.await)
        }
    }

    /// Receive into `buffer` from a connected socket.
    pub fn socket_recv<'a>(
        &self,
        handle: u64,
        buffer: &'a mut [u8],
    ) -> impl Future<Output = Result<usize>> + 'a {
        let operation = self.op(Op::SocketRecv {
            handle,
            address: buffer.as_mut_ptr() as u64,
            length: buffer.len() as u32,
        });
        async move {
            let _borrow = buffer;
            completion(operation.await)
        }
    }

    /// Wait for a signal or until `timeout_ns` elapses.
    pub fn wait_signal(
        &self,
        handle: u64,
        timeout_ns: u64,
    ) -> impl Future<Output = Result<()>> + 'static {
        let operation = self.op(Op::WaitSignal { handle, timeout_ns });
        async move {
            completion(operation.await)?;
            Ok(())
        }
    }

    /// Futex-style wait.
    pub fn futex_wait(
        &self,
        address: u64,
        expected: u32,
        timeout_ns: u64,
    ) -> impl Future<Output = Result<()>> + 'static {
        let operation = self.op(Op::FutexWait {
            address,
            expected,
            timeout_ns,
        });
        async move {
            completion(operation.await)?;
            Ok(())
        }
    }
}

/// Poll a future once with a waker that does nothing.
///
/// Re-exported so a caller can submit an operation without driving it to
/// completion, for example to test that dropping a pending future cancels it.
pub use centaur_async::poll_once;

/// Nanoseconds since boot.
pub fn now_ns() -> u64 {
    let value = sys::uptime_ns();
    if value < 0 {
        0
    } else {
        value as u64
    }
}

/// A boxed closure waiting for a fresh thread.
struct Job(Box<dyn FnOnce()>);

// SAFETY: a job is pushed by one thread and popped by exactly one new thread.
// The push/pop pair is serialised by the queue lock, which establishes the
// happens-before edge the compiler cannot see through the trait object.
unsafe impl Send for Job {}

static JOBS: SpinLock<Vec<Job>> = SpinLock::new(Vec::new());

/// The entry point of a spawned thread: run one queued job.
extern "C" fn trampoline() {
    let job = JOBS.lock().pop();
    if let Some(job) = job {
        (job.0)();
    }
    // Only this thread ends; the process (and PID 1) keeps running.
    crate::sys::thread_exit();
}

/// Run `body` on a new kernel thread with its own runtime.
///
/// `body` receives a [`Runtime`] by value and returns the future to drive on the
/// new thread. It must be `Send` because it crosses the thread boundary; the
/// future it builds does not have to be.
pub fn spawn_thread<F, Fut>(body: F) -> Result<thread::Thread>
where
    F: FnOnce(Runtime) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let job = Job(Box::new(move || {
        let runtime = match Runtime::new() {
            Ok(runtime) => runtime,
            Err(error) => {
                crate::println!("runtime: cannot create ring: {error}");
                crate::exit(70);
            }
        };
        let future = body(runtime.clone());
        runtime.block_on(future);
    }));
    JOBS.lock().push(job);
    thread::spawn(trampoline)
}
