//! A safe client for the kernel submission/completion ring.
//!
//! The ring mapping is header page, submission queue, completion queue. This
//! client owns the queue indices, encodes one [`Op`] per submission, and keeps
//! a token-to-completion map so [`centaur_async::Reactor`] can poll results.
//!
//! Submissions are executed synchronously by the kernel in v1. That is still
//! useful: the client's API is the same one an asynchronous kernel would
//! expose, and a thread-per-task runtime gives real overlap for timeouts.

use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicU32, Ordering};

use centaur_abi::RingSetup;
use centaur_async::{Op, Reactor};
use centaur_ring::cqe::Cqe;
use centaur_ring::sqe::{
    Sqe, BUF_NONE, OP_CHANNEL_RECV, OP_CHANNEL_SEND, OP_FUTEX_WAIT, OP_NOP, OP_READ,
    OP_SOCKET_ACCEPT, OP_SOCKET_CONNECT, OP_SOCKET_RECV, OP_SOCKET_SEND, OP_TIMEOUT,
    OP_WAIT_SIGNAL, OP_WRITE,
};

use crate::error::{check, Error, Result};
use crate::sys;

/// Ring header: submission head (kernel-owned).
const SQ_HEAD: u64 = 0;
/// Ring header: submission tail (user-owned).
const SQ_TAIL: u64 = 4;
/// Ring header: completion head (user-owned).
const CQ_HEAD: u64 = 8;
/// Ring header: completion tail (kernel-owned).
const CQ_TAIL: u64 = 12;

/// A submission/completion ring and its completions.
pub struct Ring {
    handle: u64,
    base: u64,
    sq_entries: u32,
    cq_entries: u32,
    sq_offset: u64,
    cq_offset: u64,
    header_offset: u64,
    next_token: u64,
    completions: BTreeMap<u64, i32>,
    outstanding: usize,
}

impl Ring {
    /// Create a ring with `sq_entries` submission and `cq_entries` completion
    /// slots (both powers of two, `cq >= sq`).
    pub fn create(sq_entries: u32, cq_entries: u32) -> Result<Self> {
        let mut setup = RingSetup::default();
        check(sys::ring_setup(sq_entries, cq_entries, &mut setup))?;
        Ok(Self {
            handle: setup.handle,
            base: setup.base,
            sq_entries: setup.sq_entries,
            cq_entries: setup.cq_entries,
            sq_offset: setup.sq_offset as u64,
            cq_offset: setup.cq_offset as u64,
            header_offset: setup.header_offset as u64,
            next_token: 0,
            completions: BTreeMap::new(),
            outstanding: 0,
        })
    }

    /// The ring capability handle.
    pub fn handle(&self) -> u64 {
        self.handle
    }

    /// Return a reference to one header word.
    fn header(&self, offset: u64) -> &AtomicU32 {
        // SAFETY: the ring mapping's first page holds four 4-byte-aligned
        // atomic words at these offsets; the mapping lives as long as `self`.
        unsafe { &*((self.base + self.header_offset + offset) as *const AtomicU32) }
    }

    /// Submit one operation, execute it, and drain any completions.
    ///
    /// Returns the completion token. On a submission error the token is still
    /// returned, with the error recorded as its completion, so callers observe
    /// exactly one result per submission.
    fn submit_raw(&mut self, op: Op) -> u64 {
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1);
        match self.push(op, token).and_then(|()| self.enter(1)) {
            Ok(()) => self.outstanding += 1,
            Err(error) => {
                // The submission never became an operation; report it as its own
                // completion so the caller observes exactly one result.
                self.completions.insert(token, -(error.code() as i32));
            }
        }
        let _ = self.drain();
        token
    }

    /// Encode `op` into the next submission slot and publish the tail.
    fn push(&mut self, op: Op, token: u64) -> Result<()> {
        self.push_sqe(encode(op, token))
    }

    /// Write one raw SQE and publish the tail.
    fn push_sqe(&mut self, sqe: Sqe) -> Result<()> {
        let tail = self.header(SQ_TAIL).load(Ordering::Relaxed);
        let head = self.header(SQ_HEAD).load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= self.sq_entries {
            return Err(Error::EAGAIN);
        }
        let slot = (tail & (self.sq_entries - 1)) as u64;
        let address = self.base + self.sq_offset + slot * 64;
        let bytes = sqe.encode();
        // SAFETY: `address` is one 64-byte SQE slot inside the ring mapping.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, 64);
        }
        self.header(SQ_TAIL)
            .store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// Ask the kernel to execute `to_submit` entries.
    fn enter(&mut self, to_submit: u32) -> Result<()> {
        let submitted = check(sys::ring_enter(self.handle, u64::from(to_submit), 0, 0))?;
        if submitted != i64::from(to_submit) {
            return Err(Error::EIO);
        }
        Ok(())
    }

    /// Ask the kernel to cancel the operation whose `user_data` is `token`.
    ///
    /// Called when a future is dropped before it completed. The kernel reports
    /// `-ENOENT` when the operation is already gone and `-EALREADY` when it has
    /// started; both are ignored, and the completion (if any) is discarded by
    /// the drain.
    pub fn cancel_operation(&mut self, token: u64) {
        let sqe = Sqe {
            opcode: centaur_ring::sqe::OP_CANCEL,
            addr: token,
            ..Sqe::default()
        };
        if self.push_sqe(sqe).is_ok() {
            let _ = self.enter(1);
        }
        let _ = self.drain();
    }

    /// Move every available completion into the token map.
    fn drain(&mut self) -> usize {
        let cq_tail = self.header(CQ_TAIL).load(Ordering::Acquire);
        let mut head = self.header(CQ_HEAD).load(Ordering::Relaxed);
        let mut count = 0;
        while head != cq_tail {
            let slot = (head & (self.cq_entries - 1)) as u64;
            let address = self.base + self.cq_offset + slot * 16;
            let mut bytes = [0u8; 16];
            // SAFETY: `address` is one 16-byte CQE slot in the mapping.
            unsafe {
                core::ptr::copy_nonoverlapping(address as *const u8, bytes.as_mut_ptr(), 16);
            }
            let entry = Cqe::decode(&bytes);
            self.completions.insert(entry.user_data, entry.result);
            self.outstanding = self.outstanding.saturating_sub(1);
            head = head.wrapping_add(1);
            count += 1;
        }
        if count > 0 {
            self.header(CQ_HEAD).store(head, Ordering::Release);
        }
        count
    }

    /// Explicitly drain completions; returns how many were copied.
    pub fn poll_completions(&mut self) -> usize {
        self.drain()
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        let _ = sys::cap_drop(self.handle);
    }
}

impl Reactor for Ring {
    fn submit(&mut self, op: Op) -> u64 {
        self.submit_raw(op)
    }

    fn poll(&mut self, token: u64) -> Option<i32> {
        self.completions.remove(&token)
    }

    fn wait(&mut self, timeout_ns: Option<u64>) -> usize {
        let drained = self.drain();
        if drained > 0 {
            return drained;
        }
        if self.outstanding == 0 {
            // Nothing is in flight, so there is no completion to wait for: the
            // executor is waiting on its own timer wheel. Sleep exactly as long
            // as it asked and let it fire the timer. This is one `nanosleep` per
            // timer event, not a poll loop.
            let nanos = timeout_ns.unwrap_or(1_000_000);
            sys::sleep_ns(nanos);
            return 0;
        }
        // Wait on the completion queue with the executor's deadline. The kernel
        // blocks until a completion lands or the deadline passes.
        let timeout = timeout_ns.unwrap_or(centaur_abi::IPC_INFINITE);
        let _ = sys::ring_wait(self.handle, 0, timeout);
        self.drain()
    }

    fn cancel(&mut self, token: u64) {
        self.cancel_operation(token);
    }
}

/// Encode one high-level operation into an SQE.
fn encode(op: Op, token: u64) -> Sqe {
    let mut sqe = Sqe {
        user_data: token,
        buf_index: BUF_NONE,
        ..Sqe::default()
    };
    match op {
        Op::Nop => sqe.opcode = OP_NOP,
        Op::Read {
            handle,
            offset,
            address,
            length,
        } => {
            sqe.opcode = OP_READ;
            sqe.handle = handle;
            sqe.addr = address;
            sqe.len = length;
            sqe.offset = offset;
        }
        Op::Write {
            handle,
            offset,
            address,
            length,
        } => {
            sqe.opcode = OP_WRITE;
            sqe.handle = handle;
            sqe.addr = address;
            sqe.len = length;
            sqe.offset = offset;
        }
        Op::ChannelSend {
            handle,
            address,
            length,
            handles,
            handle_count,
        } => {
            sqe.opcode = OP_CHANNEL_SEND;
            sqe.handle = handle;
            sqe.addr = address;
            sqe.len = length;
            sqe.offset = handles;
            sqe.handle_count = handle_count as u8;
        }
        Op::ChannelRecv {
            handle,
            address,
            length,
            handles,
            handle_count,
        } => {
            sqe.opcode = OP_CHANNEL_RECV;
            sqe.handle = handle;
            sqe.addr = address;
            sqe.len = length;
            sqe.offset = handles;
            sqe.handle_count = handle_count as u8;
        }
        Op::Timeout { nanos } => {
            sqe.opcode = OP_TIMEOUT;
            sqe.offset = nanos;
        }
        Op::WaitSignal { handle, timeout_ns } => {
            sqe.opcode = OP_WAIT_SIGNAL;
            sqe.handle = handle;
            sqe.offset = timeout_ns;
        }
        Op::FutexWait {
            address,
            expected,
            timeout_ns,
        } => {
            sqe.opcode = OP_FUTEX_WAIT;
            sqe.addr = address;
            sqe.len = expected;
            sqe.offset = timeout_ns;
        }
        Op::SocketConnect {
            handle,
            address,
            port,
        } => {
            sqe.opcode = OP_SOCKET_CONNECT;
            sqe.handle = handle;
            sqe.addr = u64::from(address);
            sqe.offset = u64::from(port);
        }
        Op::SocketAccept { handle } => {
            sqe.opcode = OP_SOCKET_ACCEPT;
            sqe.handle = handle;
        }
        Op::SocketSend {
            handle,
            address,
            length,
        } => {
            sqe.opcode = OP_SOCKET_SEND;
            sqe.handle = handle;
            sqe.addr = address;
            sqe.len = length;
        }
        Op::SocketRecv {
            handle,
            address,
            length,
        } => {
            sqe.opcode = OP_SOCKET_RECV;
            sqe.handle = handle;
            sqe.addr = address;
            sqe.len = length;
        }
    }
    sqe
}

/// Build an `Op::Read` over a mutable slice.
pub fn read_op(handle: u64, offset: u64, buffer: &mut [u8]) -> Op {
    Op::Read {
        handle,
        offset,
        address: buffer.as_mut_ptr() as u64,
        length: buffer.len() as u32,
    }
}

/// Build an `Op::Write` over a slice.
pub fn write_op(handle: u64, offset: u64, buffer: &[u8]) -> Op {
    Op::Write {
        handle,
        offset,
        address: buffer.as_ptr() as u64,
        length: buffer.len() as u32,
    }
}

/// Split a completion value into a length or an error.
pub fn completion(value: i32) -> Result<usize> {
    check(i64::from(value)).map(|value| value as usize)
}
