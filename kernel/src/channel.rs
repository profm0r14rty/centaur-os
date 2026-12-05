//! Bidirectional channels: bounded message queues that can move capabilities.
//!
//! A [`Channel`] has two [`Endpoint`]s. Sending on side `i` appends to side
//! `1 - i`'s *incoming* queue, so each direction is a separate bounded FIFO.
//! The queue is bounded by [`centaur_ipc::CHANNEL_CAPACITY`]; a sender that
//! finds it full either blocks (backpressure) or receives `EAGAIN`.
//!
//! # Closing
//!
//! The handle object is [`ChannelEnd`], an `Arc` shared by every handle to one
//! side. When the last handle to a side is dropped, [`Drop`] marks that side
//! closed and wakes both endpoints. A peer that blocked in `recv` then drains
//! whatever is queued and sees end-of-stream; a peer that blocked in `send`
//! sees `EPIPE`.
//!
//! # Handle transfer
//!
//! A message may carry up to [`centaur_ipc::MAX_MESSAGE_HANDLES`] capability
//! handles. The sender must hold `TRANSFER` on each; the handle is removed from
//! the sender's table atomically with the enqueue and re-created in the
//! receiver's table attenuated to the requested rights. This is a *move*, not a
//! copy, so the sender cannot retain the authority it gave away.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use centaur_abi::Error;
use centaur_cap::{CapToken, Handle, Rights};
use centaur_ipc::{BoundedQueue, CHANNEL_CAPACITY, MAX_MESSAGE_BYTES, MAX_MESSAGE_HANDLES};
use centaur_lock::{IrqSpinLock, WaitQueueState};

use crate::kobject::KernelObject;
use crate::process::Process;
use crate::{cpu, sched, thread};

/// One capability moved with a message.
pub struct TransferredCap {
    /// The kernel object.
    pub object: KernelObject,
    /// Rights attenuated at the sender.
    pub rights: Rights,
    /// Delegation token; the receiver inserts a child of this token.
    pub token: CapToken,
}

/// One message in a channel queue.
pub struct Message {
    /// Payload bytes (at most [`MAX_MESSAGE_BYTES`]).
    pub data: Vec<u8>,
    /// Capabilities moved with the message, already attenuated.
    pub handles: Vec<TransferredCap>,
}

/// One direction of a channel.
struct Endpoint {
    /// Messages sent by the peer and not yet received.
    incoming: IrqSpinLock<BoundedQueue<Message>>,
    /// Senders blocked on a full queue and receivers blocked on an empty one.
    waiters: IrqSpinLock<WaitQueueState>,
    /// Ring operations waiting for the same state change.
    ops: crate::opwait::OpWaiters,
    /// Set when the last handle to this endpoint is dropped.
    closed: AtomicBool,
}

/// The shared state behind both endpoints.
pub struct Channel {
    endpoints: [Endpoint; 2],
}

/// A capability handle to one side of a [`Channel`].
pub struct ChannelEnd {
    channel: Arc<Channel>,
    side: usize,
}

impl Channel {
    /// Create an empty channel and its two endpoint handles.
    pub fn create() -> (Arc<ChannelEnd>, Arc<ChannelEnd>) {
        let channel = Arc::new(Self {
            endpoints: [
                Endpoint {
                    incoming: IrqSpinLock::new(BoundedQueue::new(CHANNEL_CAPACITY)),
                    waiters: IrqSpinLock::new(WaitQueueState::new()),
                    ops: crate::opwait::OpWaiters::new(),
                    closed: AtomicBool::new(false),
                },
                Endpoint {
                    incoming: IrqSpinLock::new(BoundedQueue::new(CHANNEL_CAPACITY)),
                    waiters: IrqSpinLock::new(WaitQueueState::new()),
                    ops: crate::opwait::OpWaiters::new(),
                    closed: AtomicBool::new(false),
                },
            ],
        });
        (
            Arc::new(ChannelEnd {
                channel: Arc::clone(&channel),
                side: 0,
            }),
            Arc::new(ChannelEnd { channel, side: 1 }),
        )
    }

    fn endpoint(&self, side: usize) -> &Endpoint {
        &self.endpoints[side]
    }

    fn peer(&self, side: usize) -> &Endpoint {
        &self.endpoints[1 - side]
    }
}

impl Endpoint {
    /// Wake one thread waiting on this endpoint.
    fn wake_one(&self) {
        let waiter = self.waiters.lock().pop();
        if let Some(id) = waiter {
            sched::wake(id);
        } else {
            self.ops.wake_one();
        }
    }

    /// Wake every thread waiting on this endpoint.
    fn wake_all(&self) {
        let waiters = self.waiters.lock().drain();
        for id in waiters {
            sched::wake(id);
        }
        self.ops.wake_all();
    }
}

impl ChannelEnd {
    /// Register a thread for a multi-object wait on this end.
    pub fn register_waiter(&self, id: u64) {
        self.channel.endpoint(self.side).waiters.lock().push(id);
    }

    /// Remove a thread registered by [`ChannelEnd::register_waiter`].
    pub fn unregister_waiter(&self, id: u64) {
        let _ = self.channel.endpoint(self.side).waiters.lock().remove(id);
    }

    /// Ring operations waiting to receive on this end.
    pub fn ops(&self) -> &crate::opwait::OpWaiters {
        &self.channel.endpoint(self.side).ops
    }

    /// Ring operations waiting to send on this end.
    pub fn peer_ops(&self) -> &crate::opwait::OpWaiters {
        &self.channel.peer(self.side).ops
    }

    /// Whether the peer side has no handles left.
    #[cfg(feature = "selftest")]
    pub fn peer_closed(&self) -> bool {
        self.channel
            .endpoint(1 - self.side)
            .closed
            .load(Ordering::Acquire)
    }

    /// Whether a receive would complete immediately (a message is queued or the
    /// peer is closed).
    pub fn ready(&self) -> bool {
        let own = self.channel.endpoint(self.side);
        let peer = self.channel.peer(self.side);
        let queue = own.incoming.lock();
        !queue.is_empty() || peer.closed.load(Ordering::Acquire)
    }

    /// Send `data` and `handles` to the peer.
    ///
    /// `commit` runs only once queue space is available, with interrupts
    /// disabled and the queue lock held, so it can move handles out of the
    /// sender's table without a window in which they could be used twice.
    fn send_with<F>(&self, data: &[u8], block: bool, mut commit: F) -> Result<(), Error>
    where
        F: FnMut() -> Result<Vec<TransferredCap>, Error>,
    {
        if data.len() > MAX_MESSAGE_BYTES {
            return Err(Error::Einval);
        }
        let peer = self.channel.peer(self.side);
        loop {
            let flags = cpu::read_flags();
            cpu::disable_interrupts();
            if peer.closed.load(Ordering::Acquire) {
                cpu::write_flags(flags);
                return Err(Error::Epipe);
            }
            let mut queue = peer.incoming.lock();
            if !queue.is_full() {
                let handles = match commit() {
                    Ok(handles) => handles,
                    Err(error) => {
                        drop(queue);
                        cpu::write_flags(flags);
                        return Err(error);
                    }
                };
                let message = Message {
                    data: data.to_vec(),
                    handles,
                };
                // The queue was checked for space while this lock was held.
                let _ = queue.push(message);
                drop(queue);
                peer.wake_one();
                cpu::write_flags(flags);
                return Ok(());
            }
            if !block {
                drop(queue);
                cpu::write_flags(flags);
                return Err(Error::Eagain);
            }
            let id = thread::current_id();
            {
                let mut waiters = peer.waiters.lock();
                waiters.push(id);
            }
            drop(queue);
            sched::block_current();
            let _ = peer.waiters.lock().remove(id);
            cpu::write_flags(flags);
            if thread::interrupted() {
                return Err(Error::Eintr);
            }
        }
    }

    /// Send an already-built set of handles.
    #[cfg(feature = "selftest")]
    pub fn send_with_handles(
        &self,
        data: &[u8],
        handles: Vec<(KernelObject, Rights)>,
        block: bool,
    ) -> Result<(), Error> {
        if handles.len() > MAX_MESSAGE_HANDLES {
            return Err(Error::Einval);
        }
        self.send_with(data, block, || {
            Ok(handles
                .iter()
                .map(|(object, rights)| TransferredCap {
                    object: object.clone(),
                    rights: *rights,
                    token: CapToken::root(),
                })
                .collect())
        })
    }

    /// Receive one message, or `None` once the peer is closed and the queue is
    /// empty.
    pub fn recv(
        &self,
        max_data: usize,
        max_handles: usize,
        block: bool,
    ) -> Result<Option<Message>, Error> {
        let own = self.channel.endpoint(self.side);
        let peer = self.channel.peer(self.side);
        loop {
            let flags = cpu::read_flags();
            cpu::disable_interrupts();
            let mut queue = own.incoming.lock();
            if let Some(front) = queue.peek() {
                if front.data.len() > max_data || front.handles.len() > max_handles {
                    drop(queue);
                    cpu::write_flags(flags);
                    return Err(Error::Erange);
                }
                let message = queue.pop().expect("peeked message exists");
                drop(queue);
                // A sender may have blocked while the queue was full.
                own.wake_one();
                cpu::write_flags(flags);
                return Ok(Some(message));
            }
            if peer.closed.load(Ordering::Acquire) {
                drop(queue);
                cpu::write_flags(flags);
                return Ok(None);
            }
            if !block {
                drop(queue);
                cpu::write_flags(flags);
                return Err(Error::Eagain);
            }
            let id = thread::current_id();
            {
                let mut waiters = own.waiters.lock();
                waiters.push(id);
            }
            drop(queue);
            sched::block_current();
            let _ = own.waiters.lock().remove(id);
            cpu::write_flags(flags);
            if thread::interrupted() {
                return Err(Error::Eintr);
            }
        }
    }

    /// Put a message back at the front of the queue after a failed user copy.
    pub fn reinsert(&self, message: Message) {
        let own = self.channel.endpoint(self.side);
        let flags = cpu::read_flags();
        cpu::disable_interrupts();
        let mut queue = own.incoming.lock();
        let _ = queue.push_front(message);
        drop(queue);
        own.wake_one();
        cpu::write_flags(flags);
    }
}

impl Drop for ChannelEnd {
    fn drop(&mut self) {
        let own = self.channel.endpoint(self.side);
        own.closed.store(true, Ordering::Release);
        // Wake senders blocked on this endpoint's full queue and receivers
        // blocked on the other endpoint: both must observe the close.
        self.channel.endpoints[0].wake_all();
        self.channel.endpoints[1].wake_all();
    }
}

/// One handle moved by a channel send.
#[derive(Clone, Copy)]
pub struct Transfer {
    /// Handle in the sender's table.
    pub handle: Handle,
    /// Rights requested for the receiver (intersected with the sender's).
    pub rights: Rights,
}

/// Resolve and validate a transfer against `process`'s handle table.
///
/// Returns the object and the attenuated rights. Does not remove anything.
///
/// # Safety
///
/// `process` must be the live process whose thread is calling; callers hold no
/// references to its handle table across a blocking call.
unsafe fn resolve_transfer(
    process: *mut Process,
    transfer: Transfer,
) -> Result<(KernelObject, Rights), Error> {
    // SAFETY: the caller guarantees `process` is live and this thread owns the
    // handle table. The references end before the next blocking call.
    unsafe {
        let object = (*process)
            .handles
            .get(transfer.handle)
            .cloned()
            .ok_or(Error::Ebadf)?;
        let rights = (*process)
            .handles
            .rights(transfer.handle)
            .ok_or(Error::Ebadf)?;
        if !rights.contains(Rights::TRANSFER) {
            return Err(Error::Ecapdenied);
        }
        Ok((object, rights & transfer.rights))
    }
}

/// Send a message from `process`, moving each handle in `transfers`.
///
/// # Safety
///
/// `process` must be the live process whose thread is making the syscall.
pub unsafe fn send_from_process(
    process: *mut Process,
    end: &ChannelEnd,
    data: &[u8],
    transfers: &[Transfer],
    block: bool,
) -> Result<(), Error> {
    if process.is_null() {
        return Err(Error::Eperm);
    }
    if transfers.len() > MAX_MESSAGE_HANDLES {
        return Err(Error::Einval);
    }
    // Reject duplicate source handles: the same capability may not be moved
    // twice by one message.
    for (index, transfer) in transfers.iter().enumerate() {
        if transfers[..index]
            .iter()
            .any(|earlier| earlier.handle == transfer.handle)
        {
            return Err(Error::Einval);
        }
    }
    // Validate before blocking so an obvious error does not wait forever.
    for transfer in transfers {
        // SAFETY: forwarded from this function's contract.
        unsafe { resolve_transfer(process, *transfer)? };
    }

    end.send_with(data, block, || {
        let mut handles = Vec::with_capacity(transfers.len());
        for transfer in transfers {
            // SAFETY: `send_with` calls this with interrupts disabled and the
            // queue lock held, and the caller guarantees `process` is live. The
            // check and detach happen under one table lock, so a concurrent
            // restrict cannot strip TRANSFER between them.
            let (object, rights, token) = unsafe {
                crate::process::detach_handle(
                    process,
                    transfer.handle,
                    Rights::TRANSFER,
                    transfer.rights,
                )?
            };
            handles.push(TransferredCap {
                object,
                rights,
                token,
            });
        }
        Ok(handles)
    })
}

/// Receive one message from `end` into kernel buffers, inserting its handles
/// into `process`.
///
/// Returns `None` on end-of-stream.
///
/// # Safety
///
/// `process` must be the live process whose thread is making the syscall.
pub unsafe fn recv_into_process(
    process: *mut Process,
    end: &ChannelEnd,
    data: &mut [u8],
    handles: &mut [u64],
    block: bool,
) -> Result<Option<usize>, Error> {
    if process.is_null() {
        return Err(Error::Eperm);
    }
    let Some(message) = end.recv(data.len(), handles.len(), block)? else {
        return Ok(None);
    };
    // The receive popped the message before the receiver's table is known to
    // have room. Put it back instead of losing it when the handle limit is hit.
    // SAFETY: `process` is live.
    if unsafe { crate::process::handle_count(process) } + message.handles.len()
        > crate::limits::MAX_HANDLES_PER_PROCESS
    {
        end.reinsert(message);
        return Err(Error::Enomem);
    }
    let length = message.data.len();
    data[..length].copy_from_slice(&message.data);
    for (index, transferred) in message.handles.into_iter().enumerate() {
        // SAFETY: `process` is live and insert_child_handle serialises the
        // table. A revoke of the sender's token also revokes this copy.
        let handle = unsafe {
            crate::process::insert_child_handle(
                process,
                transferred.object,
                transferred.rights,
                &transferred.token,
            )
        }?;
        handles[index] = handle.to_raw();
    }
    Ok(Some(length))
}

/// Run the channel self-tests. Returns `true` when every check passes.
///
/// The ping-pong and handle-transfer cases use two synthetic [`Process`]
/// objects with real handle tables, so they exercise the same move/attenuate
/// code the syscall path uses. The close case blocks a real kernel thread in
/// `recv` and drops the other endpoint.
#[cfg(feature = "selftest")]
pub fn self_test() -> bool {
    use crate::mm::address_space::AddressSpace;
    use crate::sync::WaitQueue;
    use crate::vmo::Vmo;

    let Some(space_a) = AddressSpace::new_user() else {
        return false;
    };
    let Some(space_b) = AddressSpace::new_user() else {
        return false;
    };
    let mut alice = Process {
        pid: 0,
        name: alloc::string::String::from("test"),
        address_space: space_a,
        threads: Vec::new(),
        exit_status: core::sync::atomic::AtomicI32::new(i32::MIN),
        handles: centaur_cap::HandleTable::new(),
        handles_lock: centaur_lock::IrqSpinLock::new(()),
        threads_lock: centaur_lock::IrqSpinLock::new(()),
        live_threads: core::sync::atomic::AtomicU32::new(1),
        kill_pending: core::sync::atomic::AtomicBool::new(false),
        parent: None,
        state: core::sync::atomic::AtomicU8::new(0),
        exited: WaitQueue::new(),
    };
    let mut bob = Process {
        pid: 0,
        name: alloc::string::String::from("test"),
        address_space: space_b,
        threads: Vec::new(),
        exit_status: core::sync::atomic::AtomicI32::new(i32::MIN),
        handles: centaur_cap::HandleTable::new(),
        handles_lock: centaur_lock::IrqSpinLock::new(()),
        threads_lock: centaur_lock::IrqSpinLock::new(()),
        live_threads: core::sync::atomic::AtomicU32::new(1),
        kill_pending: core::sync::atomic::AtomicBool::new(false),
        parent: None,
        state: core::sync::atomic::AtomicU8::new(0),
        exited: WaitQueue::new(),
    };
    let alice_ptr: *mut Process = &mut alice;
    let bob_ptr: *mut Process = &mut bob;

    let (alice_end, bob_end) = Channel::create();
    let rights = Rights::READ | Rights::WRITE | Rights::TRANSFER | Rights::DUP;
    let alice_handle = alice
        .handles
        .insert(KernelObject::Channel(Arc::clone(&alice_end)), rights);
    let bob_handle = bob
        .handles
        .insert(KernelObject::Channel(Arc::clone(&bob_end)), rights);

    let mut passed = true;

    // --- Two processes ping-pong ---
    let mut payload = [0u8; 16];
    for round in 0..64u32 {
        let ping = round.to_le_bytes();
        // SAFETY: both processes are live and this is the only thread using
        // their tables.
        passed &= unsafe {
            send_from_process(alice_ptr, &alice_end, &ping, &[], true)
                .and_then(|()| {
                    recv_into_process(bob_ptr, &bob_end, &mut payload[..ping.len()], &mut [], true)
                })
                .is_ok_and(|length| length == Some(ping.len()))
        };
        passed &= payload[..ping.len()] == ping;

        let pong = (!round).to_le_bytes();
        // SAFETY: as above.
        passed &= unsafe {
            send_from_process(bob_ptr, &bob_end, &pong, &[], true)
                .and_then(|()| {
                    recv_into_process(
                        alice_ptr,
                        &alice_end,
                        &mut payload[..pong.len()],
                        &mut [],
                        true,
                    )
                })
                .is_ok_and(|length| length == Some(pong.len()))
        };
        passed &= payload[..pong.len()] == pong;
    }

    // --- Raw endpoint API (no process table) ---
    passed &= alice_end
        .send_with_handles(b"raw", Vec::new(), true)
        .is_ok();
    passed &= bob_end
        .recv(8, 0, true)
        .is_ok_and(|message| message.is_some_and(|message| message.data == b"raw"));

    // --- Handle transfer with attenuation ---
    let vmo = Arc::new(Vmo::new(alloc::vec![0x5Au8; 32]));
    let vmo_handle = alice.handles.insert(
        KernelObject::Vmo(vmo),
        Rights::READ | Rights::WRITE | Rights::MAP | Rights::TRANSFER,
    );
    let transfer = Transfer {
        handle: vmo_handle,
        rights: Rights::READ,
    };
    let mut moved = [0u64; 1];
    // SAFETY: both processes are live and only this thread touches them.
    passed &= unsafe {
        send_from_process(alice_ptr, &alice_end, b"cap", &[transfer], true)
            .and_then(|()| {
                recv_into_process(bob_ptr, &bob_end, &mut payload[..3], &mut moved, true)
            })
            .is_ok_and(|length| length == Some(3))
    };
    // The sender's handle is gone: the object moved.
    passed &= alice.handles.get(vmo_handle).is_none();
    let received = Handle::from_raw(moved[0]);
    passed &= bob
        .handles
        .rights(received)
        .is_some_and(|rights| rights == Rights::READ);
    passed &= matches!(bob.handles.get(received), Some(KernelObject::Vmo(_)));

    // Without TRANSFER the send is refused and the handle stays put.
    let no_transfer = alice.handles.insert(
        KernelObject::Vmo(Arc::new(Vmo::new(Vec::new()))),
        Rights::READ,
    );
    let refused = Transfer {
        handle: no_transfer,
        rights: Rights::READ,
    };
    // SAFETY: as above.
    passed &= unsafe {
        send_from_process(alice_ptr, &alice_end, b"no", &[refused], false) == Err(Error::Ecapdenied)
    };
    passed &= alice.handles.get(no_transfer).is_some();

    // --- Closing one end wakes a blocked receiver ---
    let (rx, tx) = Channel::create();
    *CLOSE_RX.lock() = Some(Arc::clone(&rx));
    CLOSE_READY.store(false, Ordering::Release);
    CLOSE_DONE.store(false, Ordering::Release);
    CLOSE_EOF.store(false, Ordering::Release);
    if sched::spawn("channel-close", close_worker, centaur_sched::Class::Normal).is_none() {
        return false;
    }
    while !CLOSE_READY.load(Ordering::Acquire) {
        sched::yield_now();
    }
    // Give the receiver time to block inside `recv`.
    sched::sleep_ms(10);
    drop(tx);
    passed &= rx.peer_closed();
    let mut spins = 0u32;
    while !CLOSE_DONE.load(Ordering::Acquire) && spins < 10_000 {
        sched::yield_now();
        spins += 1;
    }
    passed &= CLOSE_DONE.load(Ordering::Acquire);
    passed &= CLOSE_EOF.load(Ordering::Acquire);
    *CLOSE_RX.lock() = None;

    // Keep the two synthetic tables alive until every check has run.
    let _ = (alice_handle, bob_handle);

    if passed {
        crate::kqtest!("QTEST: channel ok");
        crate::kqtest!("QTEST: channel transfer ok");
        crate::kqtest!("QTEST: channel close ok");
    }
    passed
}

/// Receiver endpoint for the close test.
#[cfg(feature = "selftest")]
static CLOSE_RX: IrqSpinLock<Option<Arc<ChannelEnd>>> = IrqSpinLock::new(None);
/// Set once the close-test worker is about to block.
#[cfg(feature = "selftest")]
static CLOSE_READY: AtomicBool = AtomicBool::new(false);
/// Set when the close-test worker returns.
#[cfg(feature = "selftest")]
static CLOSE_DONE: AtomicBool = AtomicBool::new(false);
/// Whether the worker observed end-of-stream rather than an error.
#[cfg(feature = "selftest")]
static CLOSE_EOF: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "selftest")]
extern "C" fn close_worker() -> ! {
    let endpoint = CLOSE_RX.lock().as_ref().map(Arc::clone);
    if let Some(endpoint) = endpoint {
        CLOSE_READY.store(true, Ordering::Release);
        let buffer = [0u8; 8];
        let result = endpoint.recv(buffer.len(), 0, true);
        CLOSE_EOF.store(matches!(result, Ok(None)), Ordering::Release);
    }
    CLOSE_DONE.store(true, Ordering::Release);
    thread::exit_current()
}
