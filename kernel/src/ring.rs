//! Asynchronous submission/completion rings.
//!
//! A [`Ring`] owns one VMO containing a header page, a submission queue, and a
//! completion queue. Userland and the kernel share the mapping; the only
//! ordering between them is the acquire/release pairs on the four free-running
//! indices in [`RingHeader`].
//!
//! # Admission, not execution
//!
//! `ring_enter` does not perform the operation. It copies each SQE once into
//! private memory, validates it, resolves its capability, pins its user buffer,
//! and either completes it immediately or turns it into a [`PendingOp`] owned by
//! the kernel. A pending operation is finished by whichever context actually
//! resolves it: a worker thread, the network service thread, a timer expiry, or
//! the submitting syscall when the data was already there.
//!
//! # Completion
//!
//! Every completion goes through one bounded stash per ring, so the completion
//! queue keeps exactly one writer. A full completion queue never advances past
//! its ring: `cq_overflow` counts the loss.
//!
//! # Lifetime
//!
//! A pending operation holds [`RingShared`] (never `Ring`, which would be a
//! cycle) and an `Arc<Process>`, so the queue, the stash, and the user pages stay
//! alive until the operation finishes, even if the caller dropped the ring or the
//! process exited.

pub(crate) mod poll;
mod worker;

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

use centaur_abi::{ChannelHandle, Error, RingBuffer};
use centaur_cap::{Handle, Rights};
use centaur_ipc::{MAX_MESSAGE_BYTES, MAX_MESSAGE_HANDLES};
use centaur_lock::IrqSpinLock;
use centaur_mm::{PhysAddr, VirtAddr, VmError, PAGE_SIZE};
use centaur_ring::cqe::Cqe;
use centaur_ring::layout::{RingLayout, MAX_OP_BYTES};
use centaur_ring::link::{Chain, Step};
use centaur_ring::sqe::{
    Sqe, BUF_NONE, OP_CANCEL, OP_CHANNEL_RECV, OP_CHANNEL_SEND, OP_FUTEX_WAIT, OP_LINK_TIMEOUT,
    OP_NOP, OP_READ, OP_SOCKET_ACCEPT, OP_SOCKET_CONNECT, OP_SOCKET_RECV, OP_SOCKET_SEND,
    OP_TIMEOUT, OP_WAIT_SIGNAL, OP_WRITE, SQE_F_FIXED_FILE,
};
use centaur_ring::stash::{Completion, Stash};
use centaur_ring::state::{self, OpState};
use centaur_sched::TimerWheel;
use centaur_trace::events;
use centaur_vfs::SeekFrom;

use crate::hoofprint::trace;
use crate::kobject::KernelObject;
use crate::mm::{frame, usercopy};
use crate::process::Process;
use crate::vmo::Vmo;
use crate::{channel, fs, futex, sched, socket, timer};

/// Largest number of concurrently pending operations across every ring.
///
/// A pending operation holds an `Arc<Process>` and a pinned user range, so the
/// global budget is what bounds the memory an unprivileged program can tie up in
/// asynchronous operations.
pub const MAX_PENDING_OPS: u32 = 16_384;

/// Maximum number of live submission-queue poll threads.
///
/// Exiting a kernel thread retains its stack, so the number of rings that may
/// run a poll thread is capped for the life of the boot.
pub const MAX_SQPOLL_RINGS: u32 = 8;

/// Maximum number of fixed files one ring may register.
pub const MAX_FIXED_FILES: usize = 256;

/// Maximum number of SQEs in one linked chain.
///
/// A chain's successor is admitted from the worker queue, so the bound is about
/// memory and fairness, not stack depth.
pub const MAX_CHAIN: usize = 64;

/// How long a socket operation may stay pending before it times out, in ticks.
const SOCKET_OP_TIMEOUT_TICKS: u64 = 30_000;

/// The shared ring header. It occupies the first 64 bytes of the mapping.
#[repr(C)]
struct RingHeader {
    /// Consumer-owned SQ head (kernel writes).
    sq_head: AtomicU32,
    /// Producer-owned SQ tail (user writes).
    sq_tail: AtomicU32,
    /// Consumer-owned CQ head (user writes).
    cq_head: AtomicU32,
    /// Producer-owned CQ tail (kernel writes).
    cq_tail: AtomicU32,
    /// SQEs the kernel refused before execution.
    sq_dropped: AtomicU64,
    /// Completions dropped because the store could not hold them.
    cq_overflow: AtomicU64,
    /// `RING_HDR_SQPOLL` while a poll thread owns the submission queue.
    flags: AtomicU32,
    /// Operations in flight (read-only for userland).
    pending: AtomicU32,
    /// Completions produced since setup, for diagnostics.
    completed: AtomicU64,
    /// Pad to one cache line.
    _pad: [u8; 16],
}

/// State shared between the ring object and its pending operations.
pub struct RingShared {
    vmo: Arc<Vmo>,
    base: PhysAddr,
    layout: RingLayout,
    stash: IrqSpinLock<Stash>,
    cq_waiters: crate::sync::WaitQueue,
    pending: AtomicU32,
    pending_cap: u32,
    completed: AtomicU64,
    closing: AtomicBool,
    /// SQE copies for the current batch, reused across `ring_enter` calls so a
    /// batch does not allocate while it holds the submission queue.
    copies: IrqSpinLock<Vec<[u8; 64]>>,
}

impl RingShared {
    fn header(&self) -> Result<&RingHeader, Error> {
        let virtual_address = frame::phys_to_virt(self.base).ok_or(Error::Eio)?;
        // SAFETY: the VMO's first page is owned by this ring, is page-aligned,
        // and is large enough for `RingHeader` (64 bytes). The type contains
        // only atomics and padding, so shared access is sound.
        Ok(unsafe { &*(virtual_address.get() as *const RingHeader) })
    }

    fn sq_pointer(&self, index: u32) -> Result<*mut u8, Error> {
        let offset = self
            .layout
            .sq_offset
            .checked_add(u64::from(index & self.layout.sq_mask()) * 64)
            .ok_or(Error::Eio)?;
        let physical = self.base.checked_add(offset).ok_or(Error::Eio)?;
        let virtual_address = frame::phys_to_virt(physical).ok_or(Error::Eio)?;
        Ok(virtual_address.get() as *mut u8)
    }

    fn cq_pointer(&self, index: u32) -> Result<*mut u8, Error> {
        let offset = self
            .layout
            .cq_offset
            .checked_add(u64::from(index & self.layout.cq_mask()) * 16)
            .ok_or(Error::Eio)?;
        let physical = self.base.checked_add(offset).ok_or(Error::Eio)?;
        let virtual_address = frame::phys_to_virt(physical).ok_or(Error::Eio)?;
        Ok(virtual_address.get() as *mut u8)
    }

    /// Copy one SQE out of the shared SQ exactly once.
    fn copy_sqe(&self, index: u32) -> Result<[u8; 64], Error> {
        let source = self.sq_pointer(index)?;
        let mut bytes = [0u8; 64];
        // SAFETY: `source` points at one 64-byte slot inside the ring VMO, and
        // `bytes` is a distinct 64-byte kernel array.
        unsafe {
            core::ptr::copy_nonoverlapping(source, bytes.as_mut_ptr(), 64);
        }
        Ok(bytes)
    }

    /// Post one completion.
    pub(crate) fn post(&self, user_data: u64, result: i32) {
        self.post_batch(&[(user_data, result)]);
    }

    /// Post a run of completions with one stash lock and one wakeup.
    ///
    /// A batch of inline completions (the NOP benchmark path, and any run of
    /// entries that finish during admission) is appended in order. Taking the
    /// lock once per batch instead of once per entry is most of the difference
    /// between the ring and a plain syscall at batch 32.
    pub(crate) fn post_batch(&self, records: &[(u64, i32)]) {
        if records.is_empty() {
            return;
        }
        let Ok(header) = self.header() else {
            return;
        };
        let mut dropped = 0u64;
        let mut posted = 0u32;
        {
            let mut stash = self.stash.lock();
            // While the completion queue has room, write the records straight
            // into it: the stash exists for the overflow case, and going through
            // it on the common path would cost a push and a pop per completion.
            let mut tail = header.cq_tail.load(Ordering::Relaxed);
            let head = header.cq_head.load(Ordering::Acquire);
            let mut room = self
                .layout
                .cq_entries
                .saturating_sub(tail.wrapping_sub(head));
            for &(user_data, result) in records {
                if room > 0 {
                    if let Ok(destination) = self.cq_pointer(tail) {
                        let bytes = Cqe {
                            user_data,
                            result,
                            flags: 0,
                        }
                        .encode();
                        // SAFETY: `destination` is one 16-byte CQ slot owned by
                        // the kernel until the release-store below publishes it.
                        unsafe {
                            core::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, 16);
                        }
                        tail = tail.wrapping_add(1);
                        room -= 1;
                        posted += 1;
                        continue;
                    }
                }
                if !stash.push(Completion::new(user_data, result, 0)) {
                    dropped = dropped.saturating_add(1);
                }
            }
            if posted > 0 {
                header.cq_tail.store(tail, Ordering::Release);
            }
            self.drain_locked(&mut stash, header);
        }
        if dropped != 0 {
            header.cq_overflow.fetch_add(dropped, Ordering::Relaxed);
        }
        self.completed
            .fetch_add(records.len() as u64, Ordering::Relaxed);
        self.cq_waiters.wake_all();
    }

    /// Move buffered completions into the completion queue.
    pub(crate) fn drain(&self) {
        let Ok(header) = self.header() else {
            return;
        };
        let mut stash = self.stash.lock();
        if stash.is_empty() {
            return;
        }
        self.drain_locked(&mut stash, header);
    }

    fn drain_locked(&self, stash: &mut Stash, header: &RingHeader) {
        loop {
            let head = header.cq_head.load(Ordering::Acquire);
            let tail = header.cq_tail.load(Ordering::Relaxed);
            if tail.wrapping_sub(head) >= self.layout.cq_entries {
                break;
            }
            let Some(record) = stash.pop() else {
                break;
            };
            let Ok(destination) = self.cq_pointer(tail) else {
                stash.drop_counted(1);
                continue;
            };
            let cqe = Cqe {
                user_data: record.user_data,
                result: record.result,
                flags: record.flags,
            };
            let bytes = cqe.encode();
            // SAFETY: `destination` points at one 16-byte CQ slot owned by the
            // kernel until the release-store below publishes it.
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, 16);
            }
            header
                .cq_tail
                .store(tail.wrapping_add(1), Ordering::Release);
            stash.delivered();
        }
        // `fetch_max`, not `store`: a concurrent post may have counted an
        // overflow this drainer has not observed yet, and a plain store would
        // erase it.
        let dropped = stash.dropped();
        if dropped != 0 {
            header.cq_overflow.fetch_max(dropped, Ordering::Relaxed);
        }
    }

    /// Number of readable completions.
    pub(crate) fn available(&self) -> u32 {
        let Ok(header) = self.header() else {
            return 0;
        };
        let tail = header.cq_tail.load(Ordering::Acquire);
        let head = header.cq_head.load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    /// Operations in flight.
    pub(crate) fn pending(&self) -> u32 {
        self.pending.load(Ordering::Acquire)
    }

    fn can_admit(&self) -> bool {
        if self.closing.load(Ordering::Acquire) {
            return false;
        }
        if self.pending.load(Ordering::Acquire) >= self.pending_cap {
            return false;
        }
        loop {
            let current = TOTAL_PENDING.load(Ordering::Acquire);
            if current >= MAX_PENDING_OPS {
                return false;
            }
            if TOTAL_PENDING
                .compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }

    /// Undo a reservation when an operation could not be built.
    fn release_ticket(&self) {
        TOTAL_PENDING.fetch_sub(1, Ordering::AcqRel);
    }

    fn release_slot(&self) {
        RELEASES.fetch_add(1, Ordering::Relaxed);
        self.pending.fetch_sub(1, Ordering::AcqRel);
        TOTAL_PENDING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One registered fixed file: the object and the rights captured at
/// registration time.
#[derive(Clone)]
struct RegisteredFile {
    object: KernelObject,
    rights: Rights,
}

/// An asynchronous submission/completion ring.
pub struct Ring {
    shared: Arc<RingShared>,
    registered: IrqSpinLock<Vec<RingBuffer>>,
    files: IrqSpinLock<Vec<RegisteredFile>>,
    owner: IrqSpinLock<Weak<Process>>,
    poll: AtomicU8,
    poll_waiters: crate::sync::WaitQueue,
}

/// Poll-thread state values.
const POLL_OFF: u8 = 0;
const POLL_STARTING: u8 = 1;
const POLL_RUNNING: u8 = 2;
const POLL_STOPPING: u8 = 3;

impl Ring {
    /// Create a ring with a new zeroed VMO and `pending_cap` operation slots.
    pub fn create(sq_entries: u32, cq_entries: u32, pending_cap: u32) -> Result<Arc<Self>, Error> {
        let layout = RingLayout::new(sq_entries, cq_entries).map_err(|_| Error::Einval)?;
        let pending_cap = if pending_cap == 0 {
            centaur_abi::RING_DEFAULT_PENDING
        } else {
            pending_cap
        };
        if pending_cap > MAX_PENDING_OPS {
            return Err(Error::Einval);
        }
        let vmo = Arc::new(Vmo::create(layout.size).ok_or(Error::Enomem)?);
        let base = vmo.physical_base().ok_or(Error::Enomem)?;
        let shared = RingShared {
            vmo,
            base,
            layout,
            stash: IrqSpinLock::new(Stash::new(pending_cap as usize)),
            cq_waiters: crate::sync::WaitQueue::new(),
            pending: AtomicU32::new(0),
            pending_cap,
            completed: AtomicU64::new(0),
            closing: AtomicBool::new(false),
            copies: IrqSpinLock::new(Vec::new()),
        };
        Ok(Arc::new(Self {
            shared: Arc::new(shared),
            registered: IrqSpinLock::new(Vec::new()),
            files: IrqSpinLock::new(Vec::new()),
            owner: IrqSpinLock::new(Weak::new()),
            poll: AtomicU8::new(POLL_OFF),
            poll_waiters: crate::sync::WaitQueue::new(),
        }))
    }

    /// The ring's page-aligned physical base.
    pub fn physical_base(&self) -> PhysAddr {
        self.shared.base
    }

    /// The backing VMO.
    pub fn vmo(&self) -> &Arc<Vmo> {
        &self.shared.vmo
    }

    /// The validated geometry.
    pub fn layout(&self) -> RingLayout {
        self.shared.layout
    }

    /// Whether an unread completion is waiting in the completion queue.
    pub fn ready(&self) -> Result<bool, Error> {
        Ok(self.shared.available() > 0)
    }

    /// Number of operations in flight.
    #[cfg(feature = "selftest")]
    pub fn pending(&self) -> u32 {
        self.shared.pending()
    }

    /// Total completions produced so far, for diagnostics.
    #[cfg(feature = "selftest")]
    pub fn completed(&self) -> u64 {
        self.shared.completed.load(Ordering::Acquire)
    }

    /// Record the owning process.
    pub fn set_owner(&self, process: &Arc<Process>) {
        *self.owner.lock() = Arc::downgrade(process);
    }

    /// The owning process, if it is still alive.
    pub fn owner(&self) -> Option<Arc<Process>> {
        self.owner.lock().upgrade()
    }

    /// Whether a submission-queue poll thread owns the queue.
    pub fn poll_owns_sq(&self) -> bool {
        self.poll.load(Ordering::Acquire) == POLL_RUNNING
    }

    /// Poll-thread state, for diagnostics and tests.
    pub fn poll_state(&self) -> u8 {
        self.poll.load(Ordering::Acquire)
    }

    /// Register a thread for a multi-object wait on the completion queue.
    pub fn register_waiter(&self, id: u64) {
        self.shared.cq_waiters.register(id);
    }

    /// Remove a thread registered by [`Ring::register_waiter`].
    pub fn unregister_waiter(&self, id: u64) {
        self.shared.cq_waiters.unregister(id);
    }

    /// Publish or clear the header's `RING_HDR_SQPOLL` flag so userland can see
    /// that a poll thread owns the submission queue.
    fn set_header_poll_flag(&self, active: bool) {
        let Ok(header) = self.shared.header() else {
            return;
        };
        let bit = centaur_abi::RING_HDR_SQPOLL;
        if active {
            header.flags.fetch_or(bit, Ordering::Release);
        } else {
            header.flags.fetch_and(!bit, Ordering::Release);
        }
    }

    /// Wake the submission-queue poll thread, if any.
    pub fn wake_poll(&self) {
        if self.poll.load(Ordering::Acquire) != POLL_OFF {
            self.poll_waiters.wake_all();
        }
    }

    /// Register pinned user buffers with this ring.
    pub fn register(&self, process: *mut Process, buffers: &[RingBuffer]) -> Result<(), Error> {
        if process.is_null() {
            return Err(Error::Eperm);
        }
        if buffers.is_empty() || buffers.len() > 64 {
            return Err(Error::Einval);
        }
        for buffer in buffers {
            if buffer.len == 0
                || buffer.len as usize > MAX_OP_BYTES
                || !buffer.addr.is_multiple_of(PAGE_SIZE)
                || !buffer.len.is_multiple_of(PAGE_SIZE)
            {
                return Err(Error::Einval);
            }
            let end = buffer.addr.checked_add(buffer.len).ok_or(Error::Einval)?;
            if end > centaur_mm::USER_SPACE_END {
                return Err(Error::Efault);
            }
            // SAFETY: `process` is live and owned by the caller; check that the
            // whole range is currently mapped before pinning it.
            let mapped = unsafe {
                let space = &(*process).address_space;
                (0..buffer.len / PAGE_SIZE).all(|page| {
                    let page_address = buffer.addr + page * PAGE_SIZE;
                    space.contains_mapping(page_address)
                        && space
                            .translate(VirtAddr::new_unchecked(page_address))
                            .is_some()
                })
            };
            if !mapped {
                return Err(Error::Efault);
            }
        }
        // SAFETY: `process` is live; no other thread mutates its address space.
        unsafe {
            let space = &(*process).address_space;
            let mut pinned = 0usize;
            for buffer in buffers {
                match space.pin_range(VirtAddr::new_unchecked(buffer.addr), buffer.len) {
                    Ok(()) => pinned += 1,
                    Err(error) => {
                        for done in &buffers[..pinned] {
                            space.unpin_range(done.addr, done.len);
                        }
                        return Err(match error {
                            VmError::Busy => Error::Ebusy,
                            VmError::NotMapped => Error::Efault,
                            _ => Error::Einval,
                        });
                    }
                }
            }
        }
        let mut registered = self.registered.lock();
        if registered.len() + buffers.len() > 64 {
            drop(registered);
            // SAFETY: `process` is live.
            unsafe {
                for buffer in buffers {
                    (*process)
                        .address_space
                        .unpin_range(buffer.addr, buffer.len);
                }
            }
            return Err(Error::Einval);
        }
        registered.extend_from_slice(buffers);
        Ok(())
    }

    /// Release every registered buffer of the calling process.
    pub fn unregister_buffers(&self, process: *mut Process) -> Result<(), Error> {
        if process.is_null() {
            return Err(Error::Eperm);
        }
        let buffers: Vec<RingBuffer> = self.registered.lock().drain(..).collect();
        // SAFETY: `process` is live and owns the address space.
        unsafe {
            let space = &(*process).address_space;
            for buffer in buffers {
                space.unpin_range(buffer.addr, buffer.len);
            }
        }
        Ok(())
    }

    /// Release every registered fixed file.
    pub fn unregister_files(&self) {
        self.files.lock().clear();
    }

    /// Register fixed files, resolving each handle once.
    pub fn register_files(&self, process: *mut Process, handles: &[u64]) -> Result<(), Error> {
        if process.is_null() {
            return Err(Error::Eperm);
        }
        if handles.is_empty() || handles.len() > MAX_FIXED_FILES {
            return Err(Error::Einval);
        }
        let mut resolved = Vec::with_capacity(handles.len());
        for raw in handles {
            // SAFETY: `process` is live; the helper locks the handle table.
            let (object, rights) =
                unsafe { crate::process::resolve_handle_locked(process, Handle::from_raw(*raw))? };
            resolved.push(RegisteredFile { object, rights });
        }
        *self.files.lock() = resolved;
        Ok(())
    }

    /// Submit up to `to_submit` SQEs, then optionally wait for completions.
    pub fn enter(
        self: &Arc<Self>,
        process: Arc<Process>,
        to_submit: u64,
        min_complete: u64,
        flags: u64,
    ) -> Result<u64, Error> {
        let flags = u32::try_from(flags).map_err(|_| Error::Einval)?;
        if flags & !centaur_abi::RING_ENTER_WAKE != 0 {
            return Err(Error::Einval);
        }
        if flags & centaur_abi::RING_ENTER_WAKE != 0 {
            self.wake_poll();
        }
        if to_submit != 0 && self.poll_owns_sq() {
            // The poll thread is the only consumer of the submission queue.
            return Err(Error::Einval);
        }
        let submitted = if to_submit == 0 {
            0
        } else {
            self.admit_batch(&process, to_submit)?
        };
        worker::drain_due();
        self.shared.drain();
        if min_complete > 0 {
            self.wait(min_complete, centaur_abi::IPC_INFINITE)?;
        }
        Ok(u64::from(submitted))
    }

    /// Block until at least `min_complete` completions are readable.
    pub fn wait(&self, min_complete: u64, timeout_ns: u64) -> Result<u64, Error> {
        let min_complete = u32::try_from(min_complete).map_err(|_| Error::Einval)?;
        let deadline = if timeout_ns == centaur_abi::IPC_INFINITE {
            u64::MAX
        } else {
            let hz = u64::from(timer::tick_hz().max(1));
            let ticks = timeout_ns.saturating_mul(hz).div_ceil(1_000_000_000);
            sched::now_ticks().saturating_add(ticks)
        };
        loop {
            worker::drain_due();
            self.shared.drain();
            let available = self.shared.available();
            if min_complete == 0 {
                if available > 0 {
                    return Ok(u64::from(available));
                }
            } else if available >= min_complete {
                return Ok(u64::from(available));
            }
            let outstanding = self.shared.pending();
            if available + outstanding < min_complete {
                return Err(Error::Einval);
            }
            if outstanding == 0 {
                return Err(Error::Etimeout);
            }
            let shared = &self.shared;
            let satisfied = shared.cq_waiters.wait_for(deadline, &|| {
                shared.available() > 0 || shared.pending() == 0
            });
            if !satisfied {
                return Err(Error::Etimeout);
            }
        }
    }

    /// Admit one batch of SQEs.
    fn admit_batch(self: &Arc<Self>, process: &Arc<Process>, to_submit: u64) -> Result<u32, Error> {
        let shared = &self.shared;
        let header = shared.header()?;
        let tail = header.sq_tail.load(Ordering::Acquire);
        let head = header.sq_head.load(Ordering::Relaxed);
        let available = tail.wrapping_sub(head);
        let to_submit = u32::try_from(to_submit).map_err(|_| Error::Einval)?;
        if to_submit > available || to_submit > shared.layout.sq_entries {
            return Err(Error::Einval);
        }
        if to_submit == 0 {
            return Ok(0);
        }
        trace!(events::RING_SUBMIT, to_submit, 0, 0);
        // Copy the whole batch once. The producer may overwrite every slot as
        // soon as `sq_head` advances, so nothing below re-reads the ring.
        //
        // The copy buffer is reused across submissions: after the first batch
        // of a given size, `ring_enter` does not allocate at all.
        let mut scratch = shared.copies.lock();
        scratch.clear();
        for index in 0..to_submit {
            scratch.push(shared.copy_sqe(head.wrapping_add(index))?);
        }
        let entries: &[[u8; 64]] = &scratch;
        header
            .sq_head
            .store(head.wrapping_add(to_submit), Ordering::Release);

        // Inline completions are accumulated and posted once per run. Flushing
        // before any entry that may complete through a pending operation keeps
        // the completion queue in submission order.
        let mut inline: Vec<(u64, i32)> = Vec::with_capacity(to_submit as usize);
        let mut index = 0usize;
        while index < entries.len() {
            let mut end = index;
            while end + 1 < entries.len() && links(&entries[end]) {
                end += 1;
            }
            let torn = links(&entries[end]) && end + 1 == entries.len();
            let members = end - index + 1;
            if members > MAX_CHAIN {
                inline.push((
                    Sqe::decode(&entries[index]).user_data,
                    Error::Einval.to_ret() as i32,
                ));
                index = end + 1;
                continue;
            }
            if members == 1 {
                self.admit_entry(process, &entries[index], None, torn, &mut inline);
            } else {
                let chain = Arc::new(ChainRuntime::new(
                    Arc::downgrade(self),
                    process,
                    &entries[index + 1..=end],
                ));
                self.admit_entry(process, &entries[index], Some(chain), false, &mut inline);
            }
            index = end + 1;
        }
        self.shared.post_batch(&inline);
        trace!(events::RING_COMPLETE, to_submit, 0, 0);
        Ok(to_submit)
    }

    /// Admit (or reject) one submission entry.
    ///
    /// Entries that finish during admission are appended to `inline` and posted
    /// once per run; entries that become pending operations post on their own, so
    /// the run is flushed first to keep the completion queue in order.
    fn admit_entry(
        self: &Arc<Self>,
        process: &Arc<Process>,
        bytes: &[u8; 64],
        chain: Option<Arc<ChainRuntime>>,
        torn: bool,
        inline: &mut Vec<(u64, i32)>,
    ) {
        let sqe = Sqe::decode(bytes);
        if torn || !sqe.is_well_formed() {
            // A chain that runs past the end of the batch has no successor.
            inline.push((sqe.user_data, Error::Einval.to_ret() as i32));
            if let Some(chain) = chain {
                self.shared.post_batch(inline);
                inline.clear();
                chain.fail_all(self);
            }
            return;
        }
        match sqe.opcode {
            OP_NOP => {
                inline.push((sqe.user_data, 0));
                self.advance(chain, 0, inline);
                return;
            }
            OP_CANCEL => {
                let result = self.cancel(&sqe);
                inline.push((sqe.user_data, result));
                self.advance(chain, result, inline);
                return;
            }
            OP_LINK_TIMEOUT => {
                let result = match &chain {
                    Some(chain) => chain.arm(self, sqe.offset),
                    None => Error::Einval.to_ret() as i32,
                };
                inline.push((sqe.user_data, result));
                self.advance(chain, result, inline);
                return;
            }
            _ => {}
        }
        self.shared.post_batch(inline);
        inline.clear();
        match self.build_and_start(process, &sqe, chain.clone()) {
            Ok(()) => {}
            Err(error) => {
                let code = error.to_ret() as i32;
                inline.push((sqe.user_data, code));
                self.advance(chain, code, inline);
            }
        }
    }

    /// Advance a chain, flushing any inline completions first.
    ///
    /// A successor may complete immediately on a worker, so the predecessor's
    /// completions must already be in the queue when the chain step is queued.
    fn advance(
        self: &Arc<Self>,
        chain: Option<Arc<ChainRuntime>>,
        result: i32,
        inline: &mut Vec<(u64, i32)>,
    ) {
        if let Some(chain) = chain {
            self.shared.post_batch(inline);
            inline.clear();
            chain.record(self, result);
        }
    }

    /// Build the pending operation for `sqe` and start it.
    fn build_and_start(
        self: &Arc<Self>,
        process: &Arc<Process>,
        sqe: &Sqe,
        chain: Option<Arc<ChainRuntime>>,
    ) -> Result<(), Error> {
        let shared = &self.shared;
        if !shared.can_admit() {
            return Err(Error::Eagain);
        }
        // Nothing below may leave the reservation charged on failure: the ticket
        // is released once, on the error path, and owned by the operation once it
        // is published.
        let built = self.build(process, sqe, chain);
        let built = match built {
            Ok(built) => built,
            Err(error) => {
                shared.release_ticket();
                return Err(error);
            }
        };
        let operation = built.operation;
        *operation.data.lock() = built.data;
        *operation.transfers.lock() = built.transfers;
        shared.pending.fetch_add(1, Ordering::AcqRel);
        PENDING
            .lock()
            .insert(operation.token, Arc::clone(&operation));
        start(&operation);
        Ok(())
    }

    /// Resolve and validate everything an operation needs.
    fn build(
        self: &Arc<Self>,
        process: &Arc<Process>,
        sqe: &Sqe,
        chain: Option<Arc<ChainRuntime>>,
    ) -> Result<BuiltOp, Error> {
        // Resolve the capability now: a pending operation must not look at the
        // handle table after the submitting syscall returns. Operations with no
        // object (a timer, a futex word) have no handle to resolve.
        let (object, rights) = if !needs_object(sqe.opcode) {
            (None, Rights::empty())
        } else {
            let (object, rights) = self.resolve(process, sqe)?;
            (Some(object), rights)
        };
        let mut buffer = None;
        let mut socket_entry = None;
        match sqe.opcode {
            OP_READ | OP_WRITE | OP_CHANNEL_SEND | OP_CHANNEL_RECV | OP_SOCKET_SEND
            | OP_SOCKET_RECV => {
                let (address, length) = self.buffer_for(sqe)?;
                if length > 0 {
                    let writable = matches!(sqe.opcode, OP_READ | OP_CHANNEL_RECV | OP_SOCKET_RECV);
                    buffer = Some(pin_buffer(process, address, length, writable)?);
                }
            }
            _ => {}
        }
        if matches!(sqe.opcode, OP_SOCKET_CONNECT | OP_SOCKET_ACCEPT) {
            let Some(KernelObject::Socket(entry)) = &object else {
                return Err(Error::Einval);
            };
            socket_entry = Some(Arc::clone(entry));
        }
        let (data, transfers) = self.stage(process, sqe, buffer.as_ref())?;
        let token = NEXT_TOKEN.fetch_add(1, Ordering::AcqRel);
        let operation = Arc::new(PendingOp {
            token,
            ring: Arc::clone(&self.shared),
            ring_obj: Arc::downgrade(self),
            process: Arc::clone(process),
            user_data: sqe.user_data,
            opcode: sqe.opcode,
            addr: sqe.addr,
            len: sqe.len,
            offset: sqe.offset,
            handle_count: sqe.handle_count,
            object,
            rights,
            socket: socket_entry,
            buffer,
            chain,
            data: IrqSpinLock::new(Vec::new()),
            transfers: IrqSpinLock::new(Vec::new()),
            waiters: IrqSpinLock::new(None),
            futex_key: AtomicU64::new(0),
            state: AtomicU8::new(OpState::Pending.raw()),
            wake_pending: AtomicBool::new(false),
        });
        Ok(BuiltOp {
            operation,
            data,
            transfers,
        })
    }

    /// Resolve the SQE's capability, honouring the fixed-file flag.
    fn resolve(&self, process: &Arc<Process>, sqe: &Sqe) -> Result<(KernelObject, Rights), Error> {
        if sqe.flags & SQE_F_FIXED_FILE != 0 {
            let index = u32::try_from(sqe.handle).map_err(|_| Error::Einval)? as usize;
            let files = self.files.lock();
            return files
                .get(index)
                .map(|file| (file.object.clone(), file.rights))
                .ok_or(Error::Ebadf);
        }
        let process_pointer = Arc::as_ptr(process).cast_mut();
        // SAFETY: the process is held alive by `process` and the helper locks
        // its handle table.
        unsafe {
            crate::process::resolve_handle_locked(process_pointer, Handle::from_raw(sqe.handle))
        }
    }

    /// The user buffer an opcode works on.
    fn buffer_for(&self, sqe: &Sqe) -> Result<(u64, usize), Error> {
        if sqe.buf_index == BUF_NONE {
            let length = sqe.len as usize;
            if length > MAX_OP_BYTES {
                return Err(Error::Einval);
            }
            Ok((sqe.addr, length))
        } else {
            let registered = self.registered.lock();
            let buffer = registered
                .get(sqe.buf_index as usize)
                .ok_or(Error::Einval)?;
            Ok((buffer.addr, buffer.len as usize))
        }
    }

    /// Copy the channel payload and resolve its transfers.
    ///
    /// Runs before the operation is published, so a failure leaves nothing to
    /// undo beyond the buffer pin (which [`PinnedBuffer`] releases on drop).
    fn stage(
        &self,
        process: &Arc<Process>,
        sqe: &Sqe,
        buffer: Option<&PinnedBuffer>,
    ) -> Result<(Vec<u8>, Vec<channel::Transfer>), Error> {
        match sqe.opcode {
            OP_CHANNEL_SEND => {
                if sqe.handle_count as usize > MAX_MESSAGE_HANDLES {
                    return Err(Error::Einval);
                }
                let Some(buffer) = buffer else {
                    return Ok((Vec::new(), Vec::new()));
                };
                if buffer.length > MAX_MESSAGE_BYTES {
                    return Err(Error::Einval);
                }
                let mut data = alloc::vec![0u8; buffer.length];
                usercopy::copy_from_space(&process.address_space, &mut data, buffer.address)
                    .map_err(|_| Error::Efault)?;
                let mut transfers = Vec::new();
                if sqe.handle_count > 0 {
                    let count = sqe.handle_count as usize;
                    let mut descriptors = alloc::vec![ChannelHandle::default(); count];
                    let bytes = count * core::mem::size_of::<ChannelHandle>();
                    // SAFETY: `descriptors` is a live vec covering `bytes` bytes.
                    let slice = unsafe {
                        core::slice::from_raw_parts_mut(
                            descriptors.as_mut_ptr().cast::<u8>(),
                            bytes,
                        )
                    };
                    usercopy::copy_from_space(&process.address_space, slice, sqe.offset)
                        .map_err(|_| Error::Efault)?;
                    let process_pointer = Arc::as_ptr(process).cast_mut();
                    for descriptor in descriptors {
                        // SAFETY: the process is held alive by `process` and the
                        // helper locks its handle table.
                        let _ = unsafe {
                            crate::process::resolve_handle_locked(
                                process_pointer,
                                Handle::from_raw(descriptor.handle),
                            )?
                        };
                        transfers.push(channel::Transfer {
                            handle: Handle::from_raw(descriptor.handle),
                            rights: Rights::from_bits_retain(descriptor.rights as u32),
                        });
                    }
                }
                Ok((data, transfers))
            }
            OP_CHANNEL_RECV => {
                if sqe.handle_count as usize > MAX_MESSAGE_HANDLES {
                    return Err(Error::Einval);
                }
                let length = buffer
                    .map_or(0, |buffer| buffer.length)
                    .min(MAX_MESSAGE_BYTES);
                Ok((alloc::vec![0u8; length], Vec::new()))
            }
            _ => Ok((Vec::new(), Vec::new())),
        }
    }

    /// Handle `CANCEL` inline.
    fn cancel(&self, sqe: &Sqe) -> i32 {
        let target = sqe.addr;
        let all = sqe.len == 1;
        let mut cancelled = 0u32;
        let mut matched = 0u32;
        let mut too_late = false;
        let shared = &self.shared;
        let mut doomed: Vec<Arc<PendingOp>> = Vec::new();
        {
            let pending = PENDING.lock();
            for operation in pending.values() {
                if !Arc::ptr_eq(&operation.ring, shared) {
                    continue;
                }
                if !all && operation.user_data != target {
                    continue;
                }
                matched += 1;
                match operation.try_cancel() {
                    CancelOutcome::Cancelled => doomed.push(Arc::clone(operation)),
                    CancelOutcome::TooLate => too_late = true,
                    CancelOutcome::Gone => {}
                }
            }
        }
        // Post outside the registry lock: cancellation re-enters it.
        for operation in doomed {
            cancelled += 1;
            complete_cancelled(&operation);
        }
        if cancelled > 0 {
            0
        } else if matched == 0 {
            Error::Enoent.to_ret() as i32
        } else if too_late {
            Error::Ealready.to_ret() as i32
        } else {
            Error::Enoent.to_ret() as i32
        }
    }

    // --- helpers used by the kernel self-test ------------------------------

    /// Write one SQE into the shared SQ (test only).
    #[cfg(feature = "selftest")]
    pub fn test_write_sqe(&self, index: u32, sqe: &Sqe) -> Result<(), Error> {
        let destination = self.shared.sq_pointer(index)?;
        let bytes = sqe.encode();
        // SAFETY: as in `copy_sqe`, the destination is one ring slot.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, 64);
        }
        Ok(())
    }

    /// Publish an SQ tail (test only).
    #[cfg(feature = "selftest")]
    pub fn test_set_sq_tail(&self, tail: u32) -> Result<(), Error> {
        self.shared.header()?.sq_tail.store(tail, Ordering::Release);
        Ok(())
    }

    /// Read one CQE (test only).
    #[cfg(feature = "selftest")]
    pub fn test_read_cqe(&self, index: u32) -> Result<Cqe, Error> {
        let source = self.shared.cq_pointer(index)?;
        let mut bytes = [0u8; 16];
        // SAFETY: the source is one 16-byte CQ slot.
        unsafe {
            core::ptr::copy_nonoverlapping(source, bytes.as_mut_ptr(), 16);
        }
        Ok(Cqe::decode(&bytes))
    }

    /// Publish a CQ head (test only).
    #[cfg(feature = "selftest")]
    pub fn test_set_cq_head(&self, head: u32) -> Result<(), Error> {
        self.shared.header()?.cq_head.store(head, Ordering::Release);
        Ok(())
    }

    /// The CQ overflow counter (test only).
    #[cfg(feature = "selftest")]
    pub fn test_overflow(&self) -> Result<u64, Error> {
        Ok(self.shared.header()?.cq_overflow.load(Ordering::Acquire))
    }

    /// Submit `count` SQEs starting at absolute slot `tail` (test only).
    #[cfg(feature = "selftest")]
    fn test_submit(
        self: &Arc<Self>,
        process: &Arc<Process>,
        entries: &[Sqe],
        tail: u32,
    ) -> Result<u32, Error> {
        for (offset, sqe) in entries.iter().enumerate() {
            self.test_write_sqe(tail + offset as u32, sqe)?;
        }
        self.test_set_sq_tail(tail + entries.len() as u32)?;
        self.admit_batch(process, entries.len() as u64)
    }
}

/// An operation plus the payload staged for it during admission.
struct BuiltOp {
    operation: Arc<PendingOp>,
    data: Vec<u8>,
    transfers: Vec<channel::Transfer>,
}

/// A user buffer owned by a pending operation.
///
/// The pin is released on drop, which also covers an admission that fails after
/// the range was pinned but before an operation was published.
struct PinnedBuffer {
    /// Exact user address and length handed to the copy.
    address: u64,
    length: usize,
    /// Page-aligned range held in the address space.
    pin_start: u64,
    pin_length: u64,
    /// The owning process, so the address space outlives the pin.
    process: Arc<Process>,
}

impl Drop for PinnedBuffer {
    fn drop(&mut self) {
        self.process
            .address_space
            .unpin_range(self.pin_start, self.pin_length);
    }
}

/// A kernel-owned operation that outlived the syscall that submitted it.
pub struct PendingOp {
    token: u64,
    ring: Arc<RingShared>,
    ring_obj: Weak<Ring>,
    process: Arc<Process>,
    user_data: u64,
    opcode: u8,
    addr: u64,
    len: u32,
    offset: u64,
    handle_count: u8,
    object: Option<KernelObject>,
    rights: Rights,
    socket: Option<Arc<socket::SocketEntry>>,
    buffer: Option<PinnedBuffer>,
    chain: Option<Arc<ChainRuntime>>,
    data: IrqSpinLock<Vec<u8>>,
    transfers: IrqSpinLock<Vec<channel::Transfer>>,
    waiters: IrqSpinLock<Option<WaitOwner>>,
    futex_key: AtomicU64,
    state: AtomicU8,
    wake_pending: AtomicBool,
}

impl PendingOp {
    fn process_pointer(&self) -> *mut Process {
        Arc::as_ptr(&self.process).cast_mut()
    }

    fn try_cancel(&self) -> CancelOutcome {
        loop {
            let current = OpState::from_raw(self.state.load(Ordering::Acquire));
            if current.is_terminal() {
                return CancelOutcome::Gone;
            }
            match state::cancel(current) {
                state::Transition::Allowed(next) => {
                    match self.state.compare_exchange(
                        current.raw(),
                        next.raw(),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return CancelOutcome::Cancelled,
                        Err(_) => continue,
                    }
                }
                state::Transition::Denied => return CancelOutcome::TooLate,
            }
        }
    }
}

impl Drop for PendingOp {
    fn drop(&mut self) {
        // The pending slot is released by `finish` or `complete_cancelled`, the
        // two mutually exclusive terminal paths. Dropping the Arc here only
        // releases the buffer pin.
    }
}

enum CancelOutcome {
    Cancelled,
    TooLate,
    Gone,
}

/// The object a pending operation is registered on.
///
/// The op holds an `Arc` to the object (already resolved at admission) and
/// removes its token through that object, so no separate `Arc<OpWaiters>` is
/// needed and `Signal` can keep its `const` constructor.
pub(crate) enum WaitOwner {
    /// A channel endpoint; `true` selects the peer's queue (a sender waits for
    /// room on the other side).
    Channel(Arc<channel::ChannelEnd>, bool),
    /// A TCP socket.
    Socket(Arc<socket::SocketEntry>),
    /// A manual-reset signal.
    Signal(Arc<crate::signal::Signal>),
}

impl WaitOwner {
    fn waiters(&self) -> &crate::opwait::OpWaiters {
        match self {
            WaitOwner::Channel(end, peer) => {
                if *peer {
                    end.peer_ops()
                } else {
                    end.ops()
                }
            }
            WaitOwner::Socket(entry) => entry.ops(),
            WaitOwner::Signal(signal) => signal.ops(),
        }
    }

    fn remove(&self, token: u64) {
        self.waiters().remove(token);
    }
}

/// Bookkeeping for one linked chain.
pub(crate) struct ChainRuntime {
    ring: Weak<Ring>,
    process: Arc<Process>,
    chain: IrqSpinLock<Chain>,
    followers: IrqSpinLock<Vec<[u8; 64]>>,
}

impl ChainRuntime {
    fn new(ring: Weak<Ring>, process: &Arc<Process>, followers: &[[u8; 64]]) -> Self {
        Self {
            ring,
            process: Arc::clone(process),
            chain: IrqSpinLock::new(Chain::new(followers.len() as u32 + 1)),
            followers: IrqSpinLock::new(followers.to_vec()),
        }
    }

    /// Arm or clear the chain deadline.
    fn arm(self: &Arc<Self>, ring: &Arc<Ring>, duration_ns: u64) -> i32 {
        let hz = u64::from(timer::tick_hz().max(1));
        let ticks = duration_ns.saturating_mul(hz).div_ceil(1_000_000_000);
        let deadline = if duration_ns == 0 {
            0
        } else {
            sched::now_ticks().saturating_add(ticks.max(1))
        };
        self.chain.lock().arm(deadline);
        if deadline != 0 {
            CHAINS.insert(ring, self);
        }
        0
    }

    /// Fail every member that never started.
    fn fail_all(self: &Arc<Self>, ring: &Arc<Ring>) {
        let rest = self.chain.lock().fail();
        let followers: Vec<[u8; 64]> = self.followers.lock().drain(..).collect();
        for bytes in followers.iter().take(rest as usize) {
            let sqe = Sqe::decode(bytes);
            ring.shared
                .post(sqe.user_data, Error::Ecanceled.to_ret() as i32);
        }
        CHAINS.remove(self);
    }

    /// Record a member completion and schedule the successor when allowed.
    ///
    /// The successor is admitted from the worker queue, so a long chain cannot
    /// turn into deep recursion on a 32 KiB kernel stack. The chain lock is never
    /// held while the next step is scheduled: a worker that acquires it on the
    /// same CPU would otherwise spin against a descheduled holder.
    fn record(self: &Arc<Self>, ring: &Arc<Ring>, result: i32) {
        let step = {
            let mut chain = self.chain.lock();
            if result < 0 {
                Step::FailRest(chain.fail())
            } else {
                chain.member_succeeded()
            }
        };
        match step {
            Step::StartNext => worker::push_chain(Arc::clone(self)),
            Step::Finish => {
                CHAINS.remove(self);
            }
            Step::FailRest(rest) => {
                let followers: Vec<[u8; 64]> = self.followers.lock().drain(..).collect();
                for bytes in followers.iter().take(rest as usize) {
                    let sqe = Sqe::decode(bytes);
                    ring.shared
                        .post(sqe.user_data, Error::Ecanceled.to_ret() as i32);
                }
                CHAINS.remove(self);
            }
        }
    }

    /// Admit the next member. Runs on a worker thread.
    pub(crate) fn advance(self: &Arc<Self>) {
        let Some(ring) = self.ring.upgrade() else {
            return;
        };
        let next = {
            let mut followers = self.followers.lock();
            if followers.is_empty() {
                None
            } else {
                Some(followers.remove(0))
            }
        };
        let Some(bytes) = next else {
            CHAINS.remove(self);
            return;
        };
        let sqe = Sqe::decode(&bytes);
        let process = Arc::clone(&self.process);
        match ring.build_and_start(&process, &sqe, Some(Arc::clone(self))) {
            Ok(()) => {}
            Err(error) => {
                let code = error.to_ret() as i32;
                ring.shared.post(sqe.user_data, code);
                self.record(&ring, code);
            }
        }
    }

    /// Whether the deadline passed.
    fn expired(&self, now: u64) -> bool {
        self.chain.lock().expired(now)
    }
}

// --- Registry, timers, and scheduling --------------------------------------

/// Every live pending operation, keyed by a never-reused token.
static PENDING: IrqSpinLock<BTreeMap<u64, Arc<PendingOp>>> = IrqSpinLock::new(BTreeMap::new());
/// Next operation token.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
/// Operations in flight across every ring.
static TOTAL_PENDING: AtomicU32 = AtomicU32::new(0);
/// Diagnostic counters for the pending-operation accounting.
static RELEASES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "selftest")]
static FINISH_DENIED: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "selftest")]
static FINISH_CAS_LOST: AtomicU64 = AtomicU64::new(0);
static EXPIRE_BEGIN_LOST: AtomicU64 = AtomicU64::new(0);
/// Live chains with an armed deadline.
static CHAINS: ChainRegistry = ChainRegistry::new();
/// Deadline wheel keyed by operation token.
static TIMERS: IrqSpinLock<Option<TimerWheel>> = IrqSpinLock::new(None);

/// The set of chains that may still hold a deadline.
struct ChainRegistry {
    chains: IrqSpinLock<Vec<Arc<ChainRuntime>>>,
}

impl ChainRegistry {
    const fn new() -> Self {
        Self {
            chains: IrqSpinLock::new(Vec::new()),
        }
    }

    fn insert(&self, _ring: &Arc<Ring>, chain: &Arc<ChainRuntime>) {
        let mut chains = self.chains.lock();
        if !chains.iter().any(|candidate| Arc::ptr_eq(candidate, chain)) {
            chains.push(Arc::clone(chain));
        }
    }

    fn remove(&self, chain: &Arc<ChainRuntime>) {
        let mut chains = self.chains.lock();
        chains.retain(|candidate| !Arc::ptr_eq(candidate, chain));
    }
}

/// Initialise the deadline wheel and start the worker threads.
pub fn init() -> bool {
    if TIMERS.lock().is_some() {
        return true;
    }
    *TIMERS.lock() = Some(TimerWheel::new(timer::ticks()));
    worker::start()
}

/// Called from the timer interrupt on every tick.
///
/// The interrupt only decides which deadlines expired and queues their tokens.
/// The completion itself happens in thread context, where it can unpin memory
/// and post through the ring's stash.
pub fn on_tick() {
    let now = timer::ticks();
    let mut due: Vec<u64> = Vec::new();
    {
        let mut guard = TIMERS.lock();
        if let Some(wheel) = guard.as_mut() {
            for entry in wheel.advance(now) {
                due.push(entry.id);
            }
        }
    }
    let mut expired_chains: Vec<Arc<ChainRuntime>> = Vec::new();
    {
        let mut chains = CHAINS.chains.lock();
        let mut index = 0;
        while index < chains.len() {
            if chains[index].expired(now) {
                expired_chains.push(chains.remove(index));
            } else {
                index += 1;
            }
        }
    }
    if due.is_empty() && expired_chains.is_empty() {
        return;
    }
    worker::queue_due(due, expired_chains);
    worker::wake();
}

/// Complete one operation whose deadline expired.
pub(crate) fn expire(token: u64) {
    let operation = PENDING.lock().get(&token).cloned();
    let Some(operation) = operation else {
        return;
    };
    if !begin(&operation) {
        EXPIRE_BEGIN_LOST.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let result = if operation.opcode == OP_TIMEOUT {
        0
    } else {
        Error::Etimeout.to_ret() as i32
    };
    finish(&operation, result);
}

/// A wait list woke an operation. Drive it.
pub fn op_ready(token: u64) {
    let operation = PENDING.lock().get(&token).cloned();
    let Some(operation) = operation else {
        return;
    };
    if !begin(&operation) {
        operation.wake_pending.store(true, Ordering::Release);
        return;
    }
    if let Some(owner) = operation.waiters.lock().take() {
        owner.remove(token);
    }
    if !worker::push(token) {
        // The queue is sized to the global pending budget, so this cannot
        // happen while that invariant holds; complete rather than hang.
        finish(&operation, Error::Eagain.to_ret() as i32);
    }
}

/// Begin an operation: `Pending | Waiting -> Running`.
fn begin(operation: &Arc<PendingOp>) -> bool {
    let current = OpState::from_raw(operation.state.load(Ordering::Acquire));
    match state::begin(current) {
        state::Transition::Allowed(next) => operation
            .state
            .compare_exchange(
                current.raw(),
                next.raw(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok(),
        state::Transition::Denied => false,
    }
}

/// Park an operation: `Running -> Waiting`, then register and arm the deadline.
fn park(operation: &Arc<PendingOp>) {
    let current = OpState::from_raw(operation.state.load(Ordering::Acquire));
    match state::park(current) {
        state::Transition::Allowed(next) => {
            if operation
                .state
                .compare_exchange(
                    current.raw(),
                    next.raw(),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                return;
            }
        }
        state::Transition::Denied => return,
    }
    register_waiter(operation);
    if operation.wake_pending.swap(false, Ordering::AcqRel) && begin(operation) {
        let _ = worker::push(operation.token);
    }
}

/// Register an operation on the wait list its opcode waits on, and arm any
/// deadline.
fn register_waiter(operation: &Arc<PendingOp>) {
    let token = operation.token;
    let mut owner: Option<WaitOwner> = None;
    match operation.opcode {
        OP_CHANNEL_SEND => {
            if let Some(KernelObject::Channel(end)) = &operation.object {
                // A sender waits for the peer's queue to gain room.
                owner = Some(WaitOwner::Channel(Arc::clone(end), true));
            }
        }
        OP_CHANNEL_RECV => {
            if let Some(KernelObject::Channel(end)) = &operation.object {
                owner = Some(WaitOwner::Channel(Arc::clone(end), false));
            }
        }
        OP_SOCKET_CONNECT | OP_SOCKET_ACCEPT | OP_SOCKET_SEND | OP_SOCKET_RECV => {
            if let Some(entry) = &operation.socket {
                owner = Some(WaitOwner::Socket(Arc::clone(entry)));
            }
        }
        OP_WAIT_SIGNAL => {
            if let Some(KernelObject::Signal(signal)) = &operation.object {
                owner = Some(WaitOwner::Signal(Arc::clone(signal)));
            }
        }
        OP_FUTEX_WAIT => {
            let key = operation.futex_key.load(Ordering::Acquire);
            futex::register_op(key, token);
        }
        _ => {}
    }
    if let Some(owner) = &owner {
        owner.waiters().register(token);
        *operation.waiters.lock() = Some(match owner {
            WaitOwner::Channel(end, peer) => WaitOwner::Channel(Arc::clone(end), *peer),
            WaitOwner::Socket(entry) => WaitOwner::Socket(Arc::clone(entry)),
            WaitOwner::Signal(signal) => WaitOwner::Signal(Arc::clone(signal)),
        });
    }
    if let Some(deadline) = deadline_for(operation) {
        let mut guard = TIMERS.lock();
        if let Some(wheel) = guard.as_mut() {
            wheel.insert(deadline, token);
        }
    }
}

/// Absolute tick deadline for an operation, if it has one.
fn deadline_for(operation: &Arc<PendingOp>) -> Option<u64> {
    let hz = u64::from(timer::tick_hz().max(1));
    let ticks = |nanoseconds: u64| {
        nanoseconds
            .saturating_mul(hz)
            .div_ceil(1_000_000_000)
            .max(1)
    };
    match operation.opcode {
        OP_TIMEOUT => Some(sched::now_ticks().saturating_add(ticks(operation.offset))),
        OP_FUTEX_WAIT | OP_WAIT_SIGNAL => {
            if operation.offset == centaur_abi::IPC_INFINITE {
                None
            } else {
                Some(sched::now_ticks().saturating_add(ticks(operation.offset)))
            }
        }
        OP_SOCKET_CONNECT | OP_SOCKET_ACCEPT | OP_SOCKET_SEND | OP_SOCKET_RECV => {
            Some(sched::now_ticks().saturating_add(SOCKET_OP_TIMEOUT_TICKS))
        }
        _ => None,
    }
}

/// Start a freshly admitted operation.
///
/// The operation moves `Pending -> Running` first: every terminal path
/// (`finish`) and the park path only accept a running operation, so a state
/// machine that skipped this step would silently drop the completion.
fn start(operation: &Arc<PendingOp>) {
    if !begin(operation) {
        return;
    }
    match operation.opcode {
        OP_READ | OP_WRITE => {
            if matches!(operation.object, Some(KernelObject::File(_))) {
                hand_to_worker(operation);
            } else {
                finish(operation, run_inline(operation));
            }
        }
        _ => match attempt(operation) {
            Attempt::Done(result) => finish(operation, result),
            Attempt::Blocked => park(operation),
            Attempt::Worker => hand_to_worker(operation),
        },
    }
}

/// Queue a running operation for a worker.
fn hand_to_worker(operation: &Arc<PendingOp>) {
    if !worker::push(operation.token) {
        finish(operation, Error::Eagain.to_ret() as i32);
    }
}

/// Run one queued operation on a worker thread.
pub(crate) fn run_queued(token: u64) {
    let operation = PENDING.lock().get(&token).cloned();
    let Some(operation) = operation else {
        return;
    };
    let result = match operation.opcode {
        OP_TIMEOUT => 0,
        OP_FUTEX_WAIT | OP_WAIT_SIGNAL => 0,
        OP_READ | OP_WRITE => block_file_io(&operation),
        _ => match attempt(&operation) {
            Attempt::Done(result) => result,
            Attempt::Blocked => {
                park(&operation);
                return;
            }
            Attempt::Worker => Error::Eio.to_ret() as i32,
        },
    };
    finish(&operation, result);
}

/// Complete one operation with `result`.
pub(crate) fn finish(operation: &Arc<PendingOp>, result: i32) {
    let current = OpState::from_raw(operation.state.load(Ordering::Acquire));
    match state::complete(current) {
        state::Transition::Allowed(next) => {
            if operation
                .state
                .compare_exchange(
                    current.raw(),
                    next.raw(),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                return;
            }
        }
        state::Transition::Denied => return,
    }
    let removed = PENDING.lock().remove(&operation.token);
    drop(removed);
    operation.ring.post(operation.user_data, result);
    operation.ring.release_slot();
    if let Some(owner) = operation.waiters.lock().take() {
        owner.remove(operation.token);
    }
    if let (Some(chain), Some(ring)) = (&operation.chain, operation.ring_obj.upgrade()) {
        chain.record(&ring, result);
    }
}

/// Finish a cancelled operation.
fn complete_cancelled(operation: &Arc<PendingOp>) {
    let removed = PENDING.lock().remove(&operation.token);
    drop(removed);
    operation
        .ring
        .post(operation.user_data, Error::Ecanceled.to_ret() as i32);
    operation.ring.release_slot();
    if let Some(owner) = operation.waiters.lock().take() {
        owner.remove(operation.token);
    }
    if operation.opcode == OP_FUTEX_WAIT {
        futex::remove_op(operation.futex_key.load(Ordering::Acquire), operation.token);
    }
    if let (Some(chain), Some(ring)) = (&operation.chain, operation.ring_obj.upgrade()) {
        chain.record(&ring, Error::Ecanceled.to_ret() as i32);
    }
}

/// Whether a private SQE copy links to its successor.
///
/// The chain scan runs over every entry, so it reads the flag byte directly
/// instead of decoding the whole entry.
fn links(bytes: &[u8; 64]) -> bool {
    bytes[1] & centaur_ring::sqe::SQE_F_LINK != 0
}

/// Whether an opcode resolves a capability handle.
fn needs_object(opcode: u8) -> bool {
    !matches!(
        opcode,
        OP_NOP | OP_TIMEOUT | OP_FUTEX_WAIT | OP_CANCEL | OP_LINK_TIMEOUT
    )
}

/// What one attempt at executing an operation concluded.
enum Attempt {
    /// Finished with this result.
    Done(i32),
    /// The operation would block; park it on its wait list.
    Blocked,
    /// The operation needs a worker thread (it may sleep or take a lock).
    Worker,
}

// --- Per-opcode attempts ---------------------------------------------------

/// Execute an operation in the submitting context. Never blocks and never takes
/// a sleeping lock; anything that might goes to a worker.
fn attempt(operation: &Arc<PendingOp>) -> Attempt {
    match operation.opcode {
        OP_NOP => Attempt::Done(0),
        OP_TIMEOUT => Attempt::Blocked,
        OP_READ | OP_WRITE => {
            if matches!(operation.object, Some(KernelObject::File(_))) {
                Attempt::Worker
            } else {
                Attempt::Done(run_inline(operation))
            }
        }
        OP_CHANNEL_SEND => channel_send(operation),
        OP_CHANNEL_RECV => channel_recv(operation),
        OP_FUTEX_WAIT => futex_wait(operation),
        OP_WAIT_SIGNAL => wait_signal(operation),
        OP_SOCKET_CONNECT => socket_connect(operation),
        OP_SOCKET_ACCEPT => socket_accept(operation),
        OP_SOCKET_SEND => socket_send(operation),
        OP_SOCKET_RECV => socket_recv(operation),
        _ => Attempt::Done(Error::Einval.to_ret() as i32),
    }
}

/// VMO read or write, which never blocks.
fn run_inline(operation: &Arc<PendingOp>) -> i32 {
    let Some(buffer) = &operation.buffer else {
        return Error::Einval.to_ret() as i32;
    };
    let space = &operation.process.address_space;
    let Some(KernelObject::Vmo(vmo)) = &operation.object else {
        return Error::Einval.to_ret() as i32;
    };
    if operation
        .offset
        .checked_add(buffer.length as u64)
        .is_none_or(|end| end > vmo.size())
    {
        return Error::Einval.to_ret() as i32;
    }
    let mut scratch = alloc::vec![0u8; buffer.length];
    let mut copied = 0usize;
    while copied < buffer.length {
        let chunk = (buffer.length - copied).min(4096);
        if operation.opcode == OP_READ {
            if vmo
                .read_at(operation.offset + copied as u64, &mut scratch[..chunk])
                .is_err()
            {
                return Error::Einval.to_ret() as i32;
            }
            if usercopy::copy_to_space(space, buffer.address + copied as u64, &scratch[..chunk])
                .is_err()
            {
                return Error::Efault.to_ret() as i32;
            }
        } else {
            if usercopy::copy_from_space(
                space,
                &mut scratch[..chunk],
                buffer.address + copied as u64,
            )
            .is_err()
            {
                return Error::Efault.to_ret() as i32;
            }
            if vmo
                .write_at(operation.offset + copied as u64, &scratch[..chunk])
                .is_err()
            {
                return Error::Einval.to_ret() as i32;
            }
        }
        copied += chunk;
    }
    copied as i32
}

/// Blocking file read or write. Runs only on a worker.
fn block_file_io(operation: &Arc<PendingOp>) -> i32 {
    let Some(buffer) = &operation.buffer else {
        return Error::Einval.to_ret() as i32;
    };
    let Some(KernelObject::File(file)) = &operation.object else {
        return Error::Einval.to_ret() as i32;
    };
    if operation.opcode == OP_READ && !operation.rights.contains(Rights::READ) {
        return Error::Eperm.to_ret() as i32;
    }
    if operation.opcode == OP_WRITE && !operation.rights.contains(Rights::WRITE) {
        return Error::Eperm.to_ret() as i32;
    }
    let Ok(offset) = i64::try_from(operation.offset) else {
        return Error::Einval.to_ret() as i32;
    };
    if file.seek(SeekFrom::Start, offset).is_err() {
        return Error::Einval.to_ret() as i32;
    }
    let space = &operation.process.address_space;
    let mut scratch = alloc::vec![0u8; buffer.length.min(4096)];
    let mut copied = 0usize;
    while copied < buffer.length {
        let chunk = (buffer.length - copied).min(scratch.len());
        if operation.opcode == OP_READ {
            let count = match file.read(&mut scratch[..chunk]) {
                Ok(count) => count,
                Err(error) => return fs::map_error(error).to_ret() as i32,
            };
            if count == 0 {
                break;
            }
            if usercopy::copy_to_space(space, buffer.address + copied as u64, &scratch[..count])
                .is_err()
            {
                return Error::Efault.to_ret() as i32;
            }
            copied += count;
            if count < chunk {
                break;
            }
        } else {
            if usercopy::copy_from_space(
                space,
                &mut scratch[..chunk],
                buffer.address + copied as u64,
            )
            .is_err()
            {
                return Error::Efault.to_ret() as i32;
            }
            let count = match file.write(&scratch[..chunk]) {
                Ok(count) => count,
                Err(error) => return fs::map_error(error).to_ret() as i32,
            };
            copied += count;
            if count < chunk {
                break;
            }
        }
    }
    copied as i32
}

fn channel_send(operation: &Arc<PendingOp>) -> Attempt {
    let Some(KernelObject::Channel(end)) = &operation.object else {
        return Attempt::Done(Error::Einval.to_ret() as i32);
    };
    if !operation.rights.contains(Rights::WRITE) {
        return Attempt::Done(Error::Eperm.to_ret() as i32);
    }
    let data = operation.data.lock().clone();
    let transfers = operation.transfers.lock().clone();
    // SAFETY: the process is held alive by `operation`.
    let result = unsafe {
        channel::send_from_process(operation.process_pointer(), end, &data, &transfers, false)
    };
    match result {
        Ok(()) => Attempt::Done(data.len() as i32),
        Err(Error::Eagain) => Attempt::Blocked,
        Err(error) => Attempt::Done(error.to_ret() as i32),
    }
}

fn channel_recv(operation: &Arc<PendingOp>) -> Attempt {
    let Some(KernelObject::Channel(end)) = &operation.object else {
        return Attempt::Done(Error::Einval.to_ret() as i32);
    };
    if !operation.rights.contains(Rights::READ) {
        return Attempt::Done(Error::Eperm.to_ret() as i32);
    }
    let count = operation.handle_count as usize;
    let mut buffer = operation.data.lock();
    let mut handles = [0u64; MAX_MESSAGE_HANDLES];
    // SAFETY: the process is held alive by `operation`.
    let received = unsafe {
        channel::recv_into_process(
            operation.process_pointer(),
            end,
            &mut buffer,
            &mut handles[..count],
            false,
        )
    };
    match received {
        Ok(Some(length)) => {
            let Some(range) = &operation.buffer else {
                return Attempt::Done(Error::Einval.to_ret() as i32);
            };
            if usercopy::copy_to_space(
                &operation.process.address_space,
                range.address,
                &buffer[..length],
            )
            .is_err()
            {
                return Attempt::Done(Error::Efault.to_ret() as i32);
            }
            if count > 0 {
                let mut bytes = [0u8; MAX_MESSAGE_HANDLES * 8];
                for (index, handle) in handles[..count].iter().enumerate() {
                    bytes[index * 8..index * 8 + 8].copy_from_slice(&handle.to_le_bytes());
                }
                if usercopy::copy_to_space(
                    &operation.process.address_space,
                    operation.offset,
                    &bytes[..count * 8],
                )
                .is_err()
                {
                    return Attempt::Done(Error::Efault.to_ret() as i32);
                }
            }
            Attempt::Done(length as i32)
        }
        Ok(None) => Attempt::Done(0),
        Err(Error::Eagain) => Attempt::Blocked,
        Err(error) => Attempt::Done(error.to_ret() as i32),
    }
}

fn futex_wait(operation: &Arc<PendingOp>) -> Attempt {
    let space = &operation.process.address_space;
    let mut bytes = [0u8; 4];
    if usercopy::copy_from_space(space, &mut bytes, operation.addr).is_err() {
        return Attempt::Done(Error::Efault.to_ret() as i32);
    }
    if u32::from_le_bytes(bytes) != operation.len {
        return Attempt::Done(Error::Eagain.to_ret() as i32);
    }
    let Some(key) = futex::key_for(space, operation.addr) else {
        return Attempt::Done(Error::Efault.to_ret() as i32);
    };
    operation.futex_key.store(key, Ordering::Release);
    Attempt::Blocked
}

fn wait_signal(operation: &Arc<PendingOp>) -> Attempt {
    let Some(KernelObject::Signal(signal)) = &operation.object else {
        return Attempt::Done(Error::Einval.to_ret() as i32);
    };
    if !operation.rights.contains(Rights::WAIT) {
        return Attempt::Done(Error::Eperm.to_ret() as i32);
    }
    if signal.is_set() {
        Attempt::Done(0)
    } else {
        Attempt::Blocked
    }
}

fn socket_connect(operation: &Arc<PendingOp>) -> Attempt {
    let Some(entry) = &operation.socket else {
        return Attempt::Done(Error::Einval.to_ret() as i32);
    };
    if !operation
        .rights
        .contains(Rights::from_bits_retain(centaur_abi::RIGHT_CONNECT as u32))
    {
        return Attempt::Done(Error::Eperm.to_ret() as i32);
    }
    let Ok(port) = u16::try_from(operation.offset) else {
        return Attempt::Done(Error::Einval.to_ret() as i32);
    };
    let address = centaur_net::Ipv4Addr::from_u32(operation.addr as u32);
    match socket::try_connect(entry, centaur_net::tcp::Endpoint::new(address, port)) {
        Ok(true) => Attempt::Done(0),
        Ok(false) => Attempt::Blocked,
        Err(error) => Attempt::Done(error.to_ret() as i32),
    }
}

fn socket_accept(operation: &Arc<PendingOp>) -> Attempt {
    let Some(entry) = &operation.socket else {
        return Attempt::Done(Error::Einval.to_ret() as i32);
    };
    if !operation
        .rights
        .contains(Rights::from_bits_retain(centaur_abi::RIGHT_ACCEPT as u32))
    {
        return Attempt::Done(Error::Eperm.to_ret() as i32);
    }
    match socket::try_accept(entry) {
        Ok(Some(child)) => match socket::insert_socket(operation.process_pointer(), child) {
            Ok(handle) => Attempt::Done(handle as i32),
            Err(error) => Attempt::Done(error.to_ret() as i32),
        },
        Ok(None) => Attempt::Blocked,
        Err(error) => Attempt::Done(error.to_ret() as i32),
    }
}

fn socket_send(operation: &Arc<PendingOp>) -> Attempt {
    let Some(entry) = &operation.socket else {
        return Attempt::Done(Error::Einval.to_ret() as i32);
    };
    if !operation
        .rights
        .contains(Rights::from_bits_retain(centaur_abi::RIGHT_SEND as u32))
    {
        return Attempt::Done(Error::Eperm.to_ret() as i32);
    }
    let Some(buffer) = &operation.buffer else {
        return Attempt::Done(Error::Einval.to_ret() as i32);
    };
    let mut data = alloc::vec![0u8; buffer.length];
    if usercopy::copy_from_space(&operation.process.address_space, &mut data, buffer.address)
        .is_err()
    {
        return Attempt::Done(Error::Efault.to_ret() as i32);
    }
    let mut sent = 0usize;
    while sent < data.len() {
        match socket::try_send(entry, &data[sent..]) {
            Ok(Some(0)) | Ok(None) => break,
            Ok(Some(count)) => sent += count,
            Err(Error::Eagain) => break,
            Err(error) => return Attempt::Done(error.to_ret() as i32),
        }
    }
    if sent == 0 {
        Attempt::Blocked
    } else {
        Attempt::Done(sent as i32)
    }
}

fn socket_recv(operation: &Arc<PendingOp>) -> Attempt {
    let Some(entry) = &operation.socket else {
        return Attempt::Done(Error::Einval.to_ret() as i32);
    };
    if !operation
        .rights
        .contains(Rights::from_bits_retain(centaur_abi::RIGHT_RECV as u32))
    {
        return Attempt::Done(Error::Eperm.to_ret() as i32);
    }
    let Some(buffer) = &operation.buffer else {
        return Attempt::Done(Error::Einval.to_ret() as i32);
    };
    let mut data = alloc::vec![0u8; buffer.length.min(MAX_OP_BYTES)];
    match socket::try_recv(entry, &mut data) {
        Ok(Some(count)) => {
            if usercopy::copy_to_space(
                &operation.process.address_space,
                buffer.address,
                &data[..count],
            )
            .is_err()
            {
                return Attempt::Done(Error::Efault.to_ret() as i32);
            }
            Attempt::Done(count as i32)
        }
        Ok(None) => Attempt::Blocked,
        Err(error) => Attempt::Done(error.to_ret() as i32),
    }
}

/// Pin a user range for the lifetime of an operation, pre-faulting each page.
fn pin_buffer(
    process: &Arc<Process>,
    address: u64,
    length: usize,
    writable: bool,
) -> Result<PinnedBuffer, Error> {
    if length == 0 {
        return Err(Error::Einval);
    }
    let end_address = address.checked_add(length as u64).ok_or(Error::Efault)?;
    if end_address > centaur_mm::USER_SPACE_END {
        return Err(Error::Efault);
    }
    let pin_start = address & !(PAGE_SIZE - 1);
    let pin_end = (end_address + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    let pin_length = pin_end - pin_start;
    if pin_length > MAX_OP_BYTES as u64 {
        return Err(Error::Einval);
    }
    let space = &process.address_space;
    let mut page = pin_start;
    while page < pin_end {
        if space.translate(VirtAddr::new_unchecked(page)).is_none()
            && !space.handle_fault(page, writable)
        {
            return Err(Error::Efault);
        }
        page += PAGE_SIZE;
    }
    match space.pin_range(VirtAddr::new_unchecked(pin_start), pin_length) {
        Ok(()) => Ok(PinnedBuffer {
            address,
            length,
            pin_start,
            pin_length,
            process: Arc::clone(process),
        }),
        Err(VmError::Busy) => Err(Error::Ebusy),
        Err(VmError::NotMapped) => Err(Error::Efault),
        Err(_) => Err(Error::Einval),
    }
}

/// Shut a ring down: cancel every operation, stop the poll thread, drop the
/// stash. Called when the capability is dropped and when its process exits.
pub fn shutdown(ring: &Arc<Ring>) {
    ring.shared.closing.store(true, Ordering::Release);
    ring.poll.store(POLL_STOPPING, Ordering::Release);
    ring.poll_waiters.wake_all();
    ring.shared.cq_waiters.wake_all();
    let mut doomed: Vec<Arc<PendingOp>> = Vec::new();
    {
        let pending = PENDING.lock();
        for operation in pending.values() {
            if !Arc::ptr_eq(&operation.ring, &ring.shared) {
                continue;
            }
            if let CancelOutcome::Cancelled = operation.try_cancel() {
                doomed.push(Arc::clone(operation));
            }
        }
    }
    // `complete_cancelled` re-enters the registry, so it runs outside the lock.
    for operation in doomed {
        complete_cancelled(&operation);
    }
    ring.shared.drain();
    ring.shared.stash.lock().clear();
    ring.files.lock().clear();
    ring.registered.lock().clear();
}

impl Drop for Ring {
    fn drop(&mut self) {
        self.shared.closing.store(true, Ordering::Release);
        self.poll.store(POLL_STOPPING, Ordering::Release);
        self.poll_waiters.wake_all();
        self.shared.cq_waiters.wake_all();
    }
}

/// Build a synthetic process for the self-tests.
#[cfg(feature = "selftest")]
fn test_process() -> Option<Arc<Process>> {
    use centaur_cap::HandleTable;
    use core::sync::atomic::AtomicI32;

    let space = crate::mm::address_space::AddressSpace::new_user()?;
    Some(Arc::new(Process {
        pid: 1,
        name: alloc::string::String::from("ring-test"),
        address_space: space,
        threads: Vec::new(),
        exit_status: AtomicI32::new(i32::MIN),
        handles: HandleTable::new(),
        handles_lock: IrqSpinLock::new(()),
        threads_lock: IrqSpinLock::new(()),
        live_threads: AtomicU32::new(1),
        kill_pending: AtomicBool::new(false),
        parent: None,
        state: AtomicU8::new(0),
        exited: crate::sync::WaitQueue::new(),
    }))
}

/// Number of operations in flight across every ring.
#[cfg(feature = "selftest")]
pub fn total_pending() -> u32 {
    TOTAL_PENDING.load(Ordering::Acquire)
}

/// Wait until a ring reports no pending operations.
///
/// A completion becomes visible in the queue just before its slot is released,
/// so a waiter can observe the completion while the release is still in flight.
/// The self-tests use this to assert the release without racing it.
#[cfg(feature = "selftest")]
fn wait_for_pending(ring: &Arc<Ring>, spins: u32) -> bool {
    let mut count = 0;
    while ring.pending() != 0 && count < spins {
        sched::yield_now();
        count += 1;
    }
    ring.pending() == 0
}

/// Fail a chain whose deadline expired.
pub(crate) fn expire_chain(chain: &Arc<ChainRuntime>) {
    if let Some(ring) = chain.ring.upgrade() {
        chain.fail_all(&ring);
    }
}

/// Run the ring self-tests. Returns `true` when every check passes.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    let mut passed = true;
    let mut section = 0u32;
    let Some(process) = test_process() else {
        return false;
    };
    let Some(ring) = Ring::create(64, 128, 4096).ok() else {
        return false;
    };
    ring.set_owner(&process);
    if !crate::ring::init() {
        return false;
    }

    if passed {
        section = 1;
    }
    // --- NOPs complete inline and keep their order ---
    let batch: Vec<Sqe> = (0..8)
        .map(|index| Sqe {
            opcode: OP_NOP,
            user_data: 0x1000 + index,
            ..Default::default()
        })
        .collect();
    passed &= ring.enter(Arc::clone(&process), 0, 0, 0) == Ok(0);
    passed &= ring.test_submit(&process, &batch, 0) == Ok(8);
    for index in 0..8u32 {
        passed &= ring
            .test_read_cqe(index)
            .is_ok_and(|cqe| cqe.user_data == 0x1000 + u64::from(index) && cqe.result == 0);
    }
    passed &= ring.test_set_cq_head(8).is_ok();
    passed &= ring.completed() >= 8;

    if passed {
        section = 2;
    }
    // --- A timeout completes from the timer without a sleeper ---
    let started = timer::ticks();
    let timeout = Sqe {
        opcode: OP_TIMEOUT,
        offset: 20_000_000,
        user_data: 0x2000,
        ..Default::default()
    };
    passed &= ring.test_submit(&process, &[timeout], 8) == Ok(1);
    let waited = ring.wait(1, 1_000_000_000);
    passed &= waited.is_ok();
    passed &= timer::ticks().saturating_sub(started) >= 10;
    passed &= ring
        .test_read_cqe(8)
        .is_ok_and(|cqe| cqe.user_data == 0x2000 && cqe.result == 0 && cqe.user_data == 0x2000);
    passed &= ring.test_set_cq_head(9).is_ok();
    let released = wait_for_pending(&ring, 10_000);
    if !waited.is_ok() || timer::ticks().saturating_sub(started) < 10 || !released {
        crate::kqtest!(
            "QTEST: ring timeout mismatch wait={:?} elapsed={} pending={} avail={}",
            waited,
            timer::ticks().saturating_sub(started),
            ring.pending(),
            ring.shared.available()
        );
    }
    passed &= released;

    if passed {
        section = 3;
    }
    // --- The malformed corpus never panics and always completes ---
    let bad = [
        Sqe {
            opcode: 0xFF,
            user_data: 1,
            ..Default::default()
        },
        Sqe {
            opcode: OP_READ,
            handle: 0,
            addr: 0x10,
            len: 4,
            user_data: 2,
            ..Default::default()
        },
        Sqe {
            opcode: OP_READ,
            handle: 0,
            addr: 0x10,
            len: u32::MAX,
            user_data: 3,
            ..Default::default()
        },
        Sqe {
            opcode: OP_WRITE,
            handle: 0,
            addr: u64::MAX - 1,
            len: 8,
            user_data: 4,
            ..Default::default()
        },
        Sqe {
            opcode: OP_READ,
            buf_index: 999,
            user_data: 5,
            ..Default::default()
        },
        Sqe {
            opcode: OP_CHANNEL_SEND,
            handle_count: 9,
            user_data: 6,
            ..Default::default()
        },
        Sqe {
            opcode: OP_CANCEL,
            handle: 7,
            user_data: 7,
            ..Default::default()
        },
        Sqe {
            opcode: OP_LINK_TIMEOUT,
            offset: 1000,
            user_data: 8,
            ..Default::default()
        },
        Sqe {
            opcode: OP_NOP,
            flags: 1 << 5,
            user_data: 9,
            ..Default::default()
        },
        Sqe {
            opcode: OP_CHANNEL_RECV,
            flags: centaur_ring::sqe::SQE_F_FIXED_FILE,
            handle: 4095,
            user_data: 10,
            ..Default::default()
        },
    ];
    passed &= ring.test_submit(&process, &bad, 9) == Ok(bad.len() as u32);
    for (index, sqe) in bad.iter().enumerate() {
        passed &= ring
            .test_read_cqe(9 + index as u32)
            .is_ok_and(|cqe| cqe.user_data == sqe.user_data && cqe.result < 0);
    }
    passed &= ring.test_set_cq_head(9 + bad.len() as u32).is_ok();

    if passed {
        section = 4;
    }
    // --- A full completion queue is counted, never corrupted ---
    let Some(small) = Ring::create(4, 4, 16).ok() else {
        return false;
    };
    small.set_owner(&process);
    let batch: Vec<Sqe> = (0..4u32)
        .map(|index| Sqe {
            opcode: OP_NOP,
            user_data: u64::from(index),
            ..Default::default()
        })
        .collect();
    passed &= small.test_submit(&process, &batch, 0) == Ok(4);
    // Two more with a full user-owned CQ: the stash holds them until it is full.
    let extra: Vec<Sqe> = (0..2u32)
        .map(|index| Sqe {
            opcode: OP_NOP,
            user_data: 100 + u64::from(index),
            ..Default::default()
        })
        .collect();
    passed &= small.test_submit(&process, &extra, 4) == Ok(2);
    passed &= small.shared.available() == 4;
    passed &= small.test_overflow().unwrap_or(1) == 0;
    passed &= small.test_set_cq_head(4).is_ok();
    small.shared.drain();
    passed &= small.shared.available() == 2;

    if passed {
        section = 5;
    }
    // --- Cancellation ---
    let long = Sqe {
        opcode: OP_TIMEOUT,
        offset: 400_000_000,
        user_data: 0x3000,
        ..Default::default()
    };
    passed &= ring.test_submit(&process, &[long], 19) == Ok(1);
    passed &= ring.pending() == 1;
    let cancel = Sqe {
        opcode: OP_CANCEL,
        addr: 0x3000,
        user_data: 0x3001,
        ..Default::default()
    };
    passed &= ring.test_submit(&process, &[cancel], 20) == Ok(1);
    passed &= ring
        .test_read_cqe(20)
        .is_ok_and(|cqe| cqe.user_data == 0x3001 && cqe.result == 0);
    passed &= ring
        .test_read_cqe(19)
        .is_ok_and(|cqe| cqe.user_data == 0x3000 && cqe.result < 0);
    passed &= ring.test_set_cq_head(21).is_ok();
    passed &= ring.pending() == 0;
    // A second cancel finds nothing.
    let none = Sqe {
        opcode: OP_CANCEL,
        addr: 0x3000,
        user_data: 0x3002,
        ..Default::default()
    };
    passed &= ring.test_submit(&process, &[none], 21) == Ok(1);
    passed &= ring
        .test_read_cqe(21)
        .is_ok_and(|cqe| cqe.user_data == 0x3002 && cqe.result < 0);
    passed &= ring.test_set_cq_head(22).is_ok();

    if passed {
        section = 6;
    }
    // --- Linked chains ---
    let chain = [
        Sqe {
            opcode: OP_NOP,
            flags: centaur_ring::sqe::SQE_F_LINK,
            user_data: 0x4000,
            ..Default::default()
        },
        Sqe {
            opcode: OP_NOP,
            flags: centaur_ring::sqe::SQE_F_LINK,
            user_data: 0x4001,
            ..Default::default()
        },
        Sqe {
            opcode: OP_NOP,
            user_data: 0x4002,
            ..Default::default()
        },
    ];
    passed &= ring.test_submit(&process, &chain, 22) == Ok(3);
    // The successor is admitted from the worker queue, so wait for the chain.
    let mut spins = 0u32;
    while ring.shared.available() < 3 && spins < 500 {
        sched::sleep_ms(1);
        spins += 1;
    }
    passed &= ring.shared.available() >= 3;
    for index in 0..3u32 {
        passed &= ring
            .test_read_cqe(22 + index)
            .is_ok_and(|cqe| cqe.user_data == 0x4000 + u64::from(index) && cqe.result == 0);
    }
    passed &= ring.test_set_cq_head(25).is_ok();
    // A chain whose head fails cancels the rest.
    let failing = [
        Sqe {
            opcode: OP_WRITE,
            flags: centaur_ring::sqe::SQE_F_LINK,
            handle: 0,
            addr: 0x1000,
            len: 8,
            user_data: 0x4100,
            ..Default::default()
        },
        Sqe {
            opcode: OP_NOP,
            user_data: 0x4101,
            ..Default::default()
        },
    ];
    passed &= ring.test_submit(&process, &failing, 25) == Ok(2);
    passed &= ring
        .test_read_cqe(25)
        .is_ok_and(|cqe| cqe.user_data == 0x4100 && cqe.result < 0);
    passed &= ring
        .test_read_cqe(26)
        .is_ok_and(|cqe| cqe.user_data == 0x4101 && cqe.result < 0);
    passed &= ring.test_set_cq_head(27).is_ok();
    // A chain that runs past the batch is rejected.
    let torn = [Sqe {
        opcode: OP_NOP,
        flags: centaur_ring::sqe::SQE_F_LINK,
        user_data: 0x4200,
        ..Default::default()
    }];
    passed &= ring.test_submit(&process, &torn, 27) == Ok(1);
    passed &= ring
        .test_read_cqe(27)
        .is_ok_and(|cqe| cqe.user_data == 0x4200 && cqe.result < 0);
    passed &= ring.test_set_cq_head(28).is_ok();

    if passed {
        section = 7;
    }
    // --- 10 000 concurrent timers ---
    let Some(wide) = Ring::create(64, 256, 12_288).ok() else {
        return false;
    };
    wide.set_owner(&process);
    let total = 10_000u32;
    let started = timer::ticks();
    let mut seen = 0u32;
    let mut tail = 0u32;
    // Drain whatever is readable: the CQ holds 256 entries, so a 10 000-op
    // submission would otherwise leave the backlog in the stash.
    let drain = |seen: &mut u32| {
        let available = wide.shared.available();
        if available == 0 {
            return;
        }
        let head = wide
            .shared
            .header()
            .map(|header| header.cq_head.load(Ordering::Acquire))
            .unwrap_or(0);
        if wide.test_set_cq_head(head + available).is_ok() {
            *seen += available;
        }
    };
    while tail < total {
        let count = (total - tail).min(32);
        let entries: Vec<Sqe> = (0..count)
            .map(|offset| Sqe {
                opcode: OP_TIMEOUT,
                offset: 200_000_000,
                user_data: u64::from(tail + offset),
                ..Default::default()
            })
            .collect();
        if wide.test_submit(&process, &entries, tail) != Ok(count) {
            passed = false;
            break;
        }
        drain(&mut seen);
        tail += count;
    }
    let mut spins = 0u32;
    while seen < total && spins < 8_000 {
        drain(&mut seen);
        if seen >= total {
            break;
        }
        // Wait for the next completion; the predicate re-checks the counters.
        if wide.wait(0, 100_000_000).is_err() {
            // Nothing pending and nothing readable: give the completer a turn
            // before re-checking.
            sched::yield_now();
        }
        spins += 1;
    }
    let elapsed_ms = timer::ticks().saturating_sub(started);
    let released = wait_for_pending(&wide, 10_000);
    if seen != total || !released {
        crate::kqtest!("QTEST: ring 10k mismatch seen={} pending={} elapsed={} posted={} overflow={:?} stash={}",
            seen,
            wide.pending(),
            elapsed_ms,
            wide.completed(),
            wide.test_overflow(),
            wide.shared.stash.lock().len()
        );
        crate::kqtest!(
            "QTEST: ring 10k counters releases={} denied={} cas_lost={} expire_lost={}",
            RELEASES.load(Ordering::Acquire),
            FINISH_DENIED.load(Ordering::Acquire),
            FINISH_CAS_LOST.load(Ordering::Acquire),
            EXPIRE_BEGIN_LOST.load(Ordering::Acquire)
        );
    }
    passed &= seen == total;
    passed &= released;
    passed &= elapsed_ms < 3_000;

    if passed {
        section = 8;
    }
    // --- Destroying a ring with operations in flight ---
    let Some(doomed) = Ring::create(8, 16, 64).ok() else {
        return false;
    };
    doomed.set_owner(&process);
    let pending_timeout = Sqe {
        opcode: OP_TIMEOUT,
        offset: 100_000_000,
        user_data: 0x5000,
        ..Default::default()
    };
    passed &= doomed.test_submit(&process, &[pending_timeout], 0) == Ok(1);
    passed &= doomed.pending() == 1;
    let before = total_pending();
    shutdown(&doomed);
    drop(doomed);
    let mut spins = 0;
    while total_pending() >= before && spins < 100 {
        sched::sleep_ms(1);
        spins += 1;
    }
    passed &= total_pending() < before;

    if passed {
        section = 9;
    }
    // --- Registered buffers are pinned and can be released ---
    let Some(buffer_vmo) = Vmo::create(8192).map(Arc::new) else {
        return false;
    };
    let Some(buffer_base) = buffer_vmo.physical_base() else {
        return false;
    };
    let buffer_address = 0x4000_0000u64;
    let Some(buffer_virtual) = VirtAddr::try_new(buffer_address) else {
        return false;
    };
    let mapped = process.address_space.map_vmo(
        buffer_virtual,
        buffer_base,
        8192,
        centaur_mm::paging::Permissions::user_read_write(),
        Arc::clone(&buffer_vmo),
    );
    passed &= mapped.is_ok();
    let descriptor = RingBuffer {
        addr: buffer_address,
        len: 8192,
    };
    passed &= ring
        .register(Arc::as_ptr(&process).cast_mut(), &[descriptor])
        .is_ok();
    // A pinned range cannot be unmapped or re-protected.
    passed &= process.address_space.unmap(buffer_virtual, 8192).is_err()
        && process
            .address_space
            .protect(
                buffer_virtual,
                8192,
                centaur_mm::paging::Permissions::user_read_write(),
            )
            .is_err();
    passed &= ring
        .unregister_buffers(Arc::as_ptr(&process).cast_mut())
        .is_ok();
    passed &= process.address_space.unmap(buffer_virtual, 8192).is_ok();

    if passed {
        section = 10;
    }
    // --- A submission-queue poll thread owns the SQ ---
    if poll::spawn(&ring).is_ok() {
        let mut spins = 0;
        while !ring.poll_owns_sq() && spins < 100 {
            sched::sleep_ms(1);
            spins += 1;
        }
        passed &= ring.poll_owns_sq();
        passed &= ring.shared.header().is_ok_and(|header| {
            header.flags.load(Ordering::Acquire) & centaur_abi::RING_HDR_SQPOLL != 0
        });
        passed &= poll::live() >= 1;
        passed &= ring.enter(Arc::clone(&process), 1, 0, 0).is_err();
        let polled = Sqe {
            opcode: OP_NOP,
            user_data: 0x6000,
            ..Default::default()
        };
        passed &= ring.test_write_sqe(28, &polled).is_ok();
        passed &= ring.test_set_sq_tail(29).is_ok();
        passed &= ring.enter(Arc::clone(&process), 0, 0, 1).is_ok();
        let mut spins = 0;
        while ring.shared.available() == 0 && spins < 200 {
            sched::sleep_ms(1);
            spins += 1;
        }
        passed &= ring
            .test_read_cqe(28)
            .is_ok_and(|cqe| cqe.user_data == 0x6000 && cqe.result == 0);
        passed &= ring.test_set_cq_head(29).is_ok();
        shutdown(&ring);
    } else {
        passed = false;
    }

    if !passed {
        crate::kqtest!("QTEST: ring self-test failed at section {}", section);
    }
    if passed {
        crate::kqtest!("QTEST: ring ok");
        crate::kqtest!("QTEST: ring malformed ok");
        crate::kqtest!("QTEST: ring overflow ok");
        crate::kqtest!("QTEST: ring async ok");
        crate::kqtest!("QTEST: ring cancel ok");
        crate::kqtest!("QTEST: ring link ok");
        crate::kqtest!("QTEST: ring pending ok");
        crate::kqtest!("QTEST: ring teardown ok");
        crate::kqtest!("QTEST: ring register ok");
        crate::kqtest!("QTEST: ring sqpoll ok");
    }
    passed
}
