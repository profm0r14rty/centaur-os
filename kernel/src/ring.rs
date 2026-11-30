//! Asynchronous submission/completion rings.
//!
//! A [`Ring`] owns one VMO containing a header page, a submission queue, and a
//! completion queue. Userland and the kernel share the mapping; the only
//! ordering between them is the acquire/release pairs on the four free-running
//! indices in [`RingHeader`].
//!
//! Every SQE is copied into a private `[u8; 64]` before it is decoded, so a
//! racing userland write can change the ring but never the operation the kernel
//! executes. Handles, registered buffers, and user ranges are validated per
//! operation.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use centaur_abi::{ChannelHandle, Error, RingBuffer};
use centaur_cap::{Handle, Rights};
use centaur_ipc::MAX_MESSAGE_HANDLES;
use centaur_lock::IrqSpinLock;
use centaur_mm::paging::Permissions;
use centaur_mm::{PhysAddr, VirtAddr, VmError, PAGE_SIZE};
use centaur_ring::cqe::Cqe;
use centaur_ring::layout::{RingLayout, MAX_OP_BYTES};
use centaur_ring::sqe::{
    Sqe, BUF_NONE, OP_CHANNEL_RECV, OP_CHANNEL_SEND, OP_FUTEX_WAIT, OP_NOP, OP_READ,
    OP_SOCKET_ACCEPT, OP_SOCKET_CONNECT, OP_SOCKET_RECV, OP_SOCKET_SEND, OP_TIMEOUT,
    OP_WAIT_SIGNAL, OP_WRITE,
};
use centaur_trace::events;
use centaur_vfs::SeekFrom;

use crate::hoofprint::trace;
use crate::kobject::KernelObject;
use crate::mm::{frame, usercopy};
use crate::process::Process;
use crate::vmo::Vmo;
use crate::{channel, futex, sched};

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
    /// Completions dropped because the CQ was full.
    cq_overflow: AtomicU64,
    /// Reserved flags.
    flags: AtomicU32,
    /// Reserved.
    reserved: AtomicU32,
    /// Pad to one cache line.
    _pad: [u8; 24],
}

/// An asynchronous submission/completion ring.
pub struct Ring {
    vmo: Arc<Vmo>,
    base: PhysAddr,
    layout: RingLayout,
    registered: IrqSpinLock<Vec<RingBuffer>>,
}

impl Ring {
    /// Create a ring with a new zeroed VMO.
    pub fn create(sq_entries: u32, cq_entries: u32) -> Result<Arc<Self>, Error> {
        let layout = RingLayout::new(sq_entries, cq_entries).map_err(|_| Error::Einval)?;
        let vmo = Arc::new(Vmo::create(layout.size).ok_or(Error::Enomem)?);
        let base = vmo.physical_base().ok_or(Error::Enomem)?;
        Ok(Arc::new(Self {
            vmo,
            base,
            layout,
            registered: IrqSpinLock::new(Vec::new()),
        }))
    }

    /// The ring's page-aligned physical base.
    pub fn physical_base(&self) -> PhysAddr {
        self.base
    }

    /// The backing VMO.
    pub fn vmo(&self) -> &Arc<Vmo> {
        &self.vmo
    }

    /// The validated geometry.
    pub fn layout(&self) -> RingLayout {
        self.layout
    }

    /// Whether an unread completion is waiting in the CQ.
    pub fn ready(&self) -> Result<bool, Error> {
        let header = self.header()?;
        let tail = header.cq_tail.load(Ordering::Acquire);
        let head = header.cq_head.load(Ordering::Acquire);
        Ok(tail != head)
    }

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

    /// Publish one completion, or count it as overflow when the CQ is full.
    fn complete(&self, cqe: Cqe) -> Result<(), Error> {
        let header = self.header()?;
        let tail = header.cq_tail.load(Ordering::Relaxed);
        let head = header.cq_head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= self.layout.cq_entries {
            header.cq_overflow.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        let destination = self.cq_pointer(tail)?;
        let bytes = cqe.encode();
        // SAFETY: `destination` points at one 16-byte CQ slot owned by the
        // kernel until the release-store below publishes it.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, 16);
        }
        header
            .cq_tail
            .store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// Submit up to `to_submit` SQEs and synchronously execute them.
    pub fn enter(
        &self,
        process: *mut Process,
        to_submit: u64,
        min_complete: u64,
        flags: u64,
    ) -> Result<u64, Error> {
        if flags != 0 {
            return Err(Error::Einval);
        }
        let header = self.header()?;
        let tail = header.sq_tail.load(Ordering::Acquire);
        let head = header.sq_head.load(Ordering::Relaxed);
        let available = tail.wrapping_sub(head);
        let to_submit = u32::try_from(to_submit).map_err(|_| Error::Einval)?;
        if to_submit > available || to_submit > self.layout.sq_entries {
            return Err(Error::Einval);
        }
        if min_complete > u64::from(to_submit) {
            return Err(Error::Einval);
        }
        trace!(events::RING_SUBMIT, to_submit, min_complete, 0);
        let mut current = head;
        for _ in 0..to_submit {
            let bytes = self.copy_sqe(current)?;
            // Publish the consumed slot before executing, so a long-running
            // operation (timeout, futex, channel) does not stall the producer.
            current = current.wrapping_add(1);
            header.sq_head.store(current, Ordering::Release);
            let sqe = Sqe::decode(&bytes);
            let result = self.execute(process, &sqe);
            let cqe = Cqe {
                user_data: sqe.user_data,
                result,
                flags: 0,
            };
            self.complete(cqe)?;
        }
        trace!(events::RING_COMPLETE, to_submit, 0, 0);
        Ok(u64::from(to_submit))
    }

    /// Register pinned user buffers with this ring.
    pub fn register(&self, process: *mut Process, buffers: &[RingBuffer]) -> Result<(), Error> {
        if process.is_null() {
            return Err(Error::Eperm);
        }
        if buffers.is_empty() || buffers.len() > 64 {
            return Err(Error::Einval);
        }
        // Validate everything before pinning anything.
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
        registered.extend_from_slice(buffers);
        Ok(())
    }

    fn execute(&self, process: *mut Process, sqe: &Sqe) -> i32 {
        match self.execute_inner(process, sqe) {
            Ok(value) => value as i32,
            Err(error) => error.to_ret() as i32,
        }
    }

    fn execute_inner(&self, process: *mut Process, sqe: &Sqe) -> Result<u64, Error> {
        if !sqe.is_well_formed() || sqe.flags != 0 {
            return Err(Error::Einval);
        }
        if sqe.buf_index != BUF_NONE && sqe.opcode <= OP_WRITE && (sqe.addr != 0 || sqe.len != 0) {
            return Err(Error::Einval);
        }
        match sqe.opcode {
            OP_NOP => Ok(0),
            OP_SOCKET_CONNECT => self.socket_connect(process, sqe),
            OP_SOCKET_ACCEPT => self.socket_accept(process, sqe),
            OP_SOCKET_SEND => self.socket_send(process, sqe),
            OP_SOCKET_RECV => self.socket_recv(process, sqe),
            OP_READ => self.read(process, sqe),
            OP_WRITE => self.write(process, sqe),
            OP_CHANNEL_SEND => self.channel_send(process, sqe),
            OP_CHANNEL_RECV => self.channel_recv(process, sqe),
            OP_TIMEOUT => {
                sched::sleep_ns(sqe.offset);
                Ok(0)
            }
            OP_FUTEX_WAIT => futex::wait_on(process, sqe.addr, sqe.len, sqe.offset),
            OP_WAIT_SIGNAL => {
                // SAFETY: `process` is the ring's owning process for this call.
                let (object, rights) = unsafe { resolve(process, sqe.handle)? };
                if !rights.contains(Rights::WAIT) {
                    return Err(Error::Eperm);
                }
                let KernelObject::Signal(signal) = object else {
                    return Err(Error::Einval);
                };
                signal.wait(sqe.offset)?;
                Ok(0)
            }
            _ => Err(Error::Einval),
        }
    }

    fn socket_connect(&self, process: *mut Process, sqe: &Sqe) -> Result<u64, Error> {
        let entry = crate::socket::resolve_socket(process, sqe.handle, centaur_abi::RIGHT_CONNECT)?;
        let port = u16::try_from(sqe.offset).map_err(|_| Error::Einval)?;
        let address = centaur_net::Ipv4Addr::from_u32(sqe.addr as u32);
        crate::socket::connect(&entry, centaur_net::tcp::Endpoint::new(address, port))?;
        Ok(0)
    }

    fn socket_accept(&self, process: *mut Process, sqe: &Sqe) -> Result<u64, Error> {
        let entry = crate::socket::resolve_socket(process, sqe.handle, centaur_abi::RIGHT_ACCEPT)?;
        let child = crate::socket::accept(&entry)?;
        crate::socket::insert_socket(process, child)
    }

    fn socket_send(&self, process: *mut Process, sqe: &Sqe) -> Result<u64, Error> {
        let (address, length) = self.buffer(sqe)?;
        let entry = crate::socket::resolve_socket(process, sqe.handle, centaur_abi::RIGHT_SEND)?;
        let mut scratch = [0u8; 4096];
        let mut sent = 0usize;
        while sent < length {
            let chunk = (length - sent).min(scratch.len());
            usercopy::copy_from_user(&mut scratch[..chunk], address + sent as u64)
                .map_err(|_| Error::Efault)?;
            let count = crate::socket::send(&entry, &scratch[..chunk])?;
            sent += count;
            if count < chunk {
                break;
            }
        }
        Ok(sent as u64)
    }

    fn socket_recv(&self, process: *mut Process, sqe: &Sqe) -> Result<u64, Error> {
        let (address, length) = self.buffer(sqe)?;
        let entry = crate::socket::resolve_socket(process, sqe.handle, centaur_abi::RIGHT_RECV)?;
        let mut scratch = [0u8; 4096];
        let chunk = length.min(scratch.len());
        let count = crate::socket::recv(&entry, &mut scratch[..chunk])?;
        usercopy::copy_to_user(address, &scratch[..count]).map_err(|_| Error::Efault)?;
        Ok(count as u64)
    }

    fn buffer(&self, sqe: &Sqe) -> Result<(u64, usize), Error> {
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

    fn read(&self, process: *mut Process, sqe: &Sqe) -> Result<u64, Error> {
        let (address, length) = self.buffer(sqe)?;
        // SAFETY: `process` is the ring's owning process for this call.
        let object = unsafe { resolve(process, sqe.handle)? };
        let mut scratch = [0u8; 4096];
        let mut copied = 0usize;
        match object.0 {
            KernelObject::Vmo(vmo) => {
                let offset = sqe.offset;
                if offset
                    .checked_add(length as u64)
                    .is_none_or(|end| end > vmo.size())
                {
                    return Err(Error::Einval);
                }
                while copied < length {
                    let chunk = (length - copied).min(scratch.len());
                    vmo.read_at(offset + copied as u64, &mut scratch[..chunk])
                        .map_err(|_| Error::Einval)?;
                    usercopy::copy_to_user(address + copied as u64, &scratch[..chunk])
                        .map_err(|_| Error::Efault)?;
                    copied += chunk;
                }
            }
            KernelObject::File(file) => {
                if !object.1.contains(Rights::READ) {
                    return Err(Error::Eperm);
                }
                let offset = i64::try_from(sqe.offset).map_err(|_| Error::Einval)?;
                file.seek(SeekFrom::Start, offset)
                    .map_err(crate::fs::map_error)?;
                while copied < length {
                    let chunk = (length - copied).min(scratch.len());
                    let count = file
                        .read(&mut scratch[..chunk])
                        .map_err(crate::fs::map_error)?;
                    if count == 0 {
                        break;
                    }
                    usercopy::copy_to_user(address + copied as u64, &scratch[..count])
                        .map_err(|_| Error::Efault)?;
                    copied += count;
                    if count < chunk {
                        break;
                    }
                }
            }
            _ => return Err(Error::Einval),
        }
        Ok(copied as u64)
    }

    fn write(&self, process: *mut Process, sqe: &Sqe) -> Result<u64, Error> {
        let (address, length) = self.buffer(sqe)?;
        // SAFETY: `process` is the ring's owning process for this call.
        let object = unsafe { resolve(process, sqe.handle)? };
        let mut scratch = [0u8; 4096];
        let mut copied = 0usize;
        match object.0 {
            KernelObject::Vmo(vmo) => {
                let offset = sqe.offset;
                if offset
                    .checked_add(length as u64)
                    .is_none_or(|end| end > vmo.size())
                {
                    return Err(Error::Einval);
                }
                while copied < length {
                    let chunk = (length - copied).min(scratch.len());
                    usercopy::copy_from_user(&mut scratch[..chunk], address + copied as u64)
                        .map_err(|_| Error::Efault)?;
                    vmo.write_at(offset + copied as u64, &scratch[..chunk])
                        .map_err(|_| Error::Einval)?;
                    copied += chunk;
                }
            }
            KernelObject::File(file) => {
                if !object.1.contains(Rights::WRITE) {
                    return Err(Error::Eperm);
                }
                let offset = i64::try_from(sqe.offset).map_err(|_| Error::Einval)?;
                file.seek(SeekFrom::Start, offset)
                    .map_err(crate::fs::map_error)?;
                while copied < length {
                    let chunk = (length - copied).min(scratch.len());
                    usercopy::copy_from_user(&mut scratch[..chunk], address + copied as u64)
                        .map_err(|_| Error::Efault)?;
                    let count = file
                        .write(&scratch[..chunk])
                        .map_err(crate::fs::map_error)?;
                    copied += count;
                    if count < chunk {
                        break;
                    }
                }
            }
            _ => return Err(Error::Einval),
        }
        Ok(copied as u64)
    }

    fn channel_send(&self, process: *mut Process, sqe: &Sqe) -> Result<u64, Error> {
        let (address, length) = self.buffer(sqe)?;
        let count = sqe.handle_count as usize;
        if count > MAX_MESSAGE_HANDLES {
            return Err(Error::Einval);
        }
        // SAFETY: `process` is the ring's owning process for this call.
        let (object, rights) = unsafe { resolve(process, sqe.handle)? };
        if !rights.contains(Rights::WRITE) {
            return Err(Error::Eperm);
        }
        let KernelObject::Channel(end) = object else {
            return Err(Error::Einval);
        };
        let mut data = alloc::vec![0u8; length];
        if length > 0 {
            usercopy::copy_from_user(&mut data, address).map_err(|_| Error::Efault)?;
        }
        let mut descriptors = alloc::vec![ChannelHandle::default(); count];
        if count > 0 {
            let byte_len = count * core::mem::size_of::<ChannelHandle>();
            // SAFETY: `descriptors` is a live `Vec<ChannelHandle>` and the byte
            // slice covers its whole allocation.
            let bytes = unsafe {
                core::slice::from_raw_parts_mut(descriptors.as_mut_ptr().cast::<u8>(), byte_len)
            };
            usercopy::copy_from_user(bytes, sqe.offset).map_err(|_| Error::Efault)?;
        }
        let transfers: Vec<channel::Transfer> = descriptors
            .iter()
            .map(|descriptor| channel::Transfer {
                handle: Handle::from_raw(descriptor.handle),
                rights: Rights::from_bits_retain(descriptor.rights as u32),
            })
            .collect();
        // SAFETY: `process` is live and owned by the calling thread.
        unsafe { channel::send_from_process(process, &end, &data, &transfers, true) }?;
        Ok(length as u64)
    }

    fn channel_recv(&self, process: *mut Process, sqe: &Sqe) -> Result<u64, Error> {
        let (address, length) = self.buffer(sqe)?;
        let count = sqe.handle_count as usize;
        if count > MAX_MESSAGE_HANDLES {
            return Err(Error::Einval);
        }
        // SAFETY: `process` is the ring's owning process for this call.
        let (object, rights) = unsafe { resolve(process, sqe.handle)? };
        if !rights.contains(Rights::READ) {
            return Err(Error::Eperm);
        }
        let KernelObject::Channel(end) = object else {
            return Err(Error::Einval);
        };
        let mut data = alloc::vec![0u8; length];
        let mut handles = [0u64; MAX_MESSAGE_HANDLES];
        // SAFETY: `process` is live and owned by the calling thread.
        let Some(received) = (unsafe {
            channel::recv_into_process(process, &end, &mut data, &mut handles[..count], true)
        })?
        else {
            return Ok(0);
        };
        if received > 0 {
            usercopy::copy_to_user(address, &data[..received]).map_err(|_| Error::Efault)?;
        }
        if count > 0 {
            let mut bytes = alloc::vec![0u8; count * 8];
            for (index, handle) in handles[..count].iter().enumerate() {
                bytes[index * 8..index * 8 + 8].copy_from_slice(&handle.to_le_bytes());
            }
            usercopy::copy_to_user(sqe.offset, &bytes).map_err(|_| Error::Efault)?;
        }
        Ok(received as u64)
    }

    // --- helpers used by the kernel self-test ------------------------------

    /// Write one SQE into the shared SQ (test only).
    pub fn test_write_sqe(&self, index: u32, sqe: &Sqe) -> Result<(), Error> {
        let destination = self.sq_pointer(index)?;
        let bytes = sqe.encode();
        // SAFETY: as in `copy_sqe`, the destination is one ring slot.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, 64);
        }
        Ok(())
    }

    /// Publish an SQ tail (test only).
    pub fn test_set_sq_tail(&self, tail: u32) -> Result<(), Error> {
        self.header()?.sq_tail.store(tail, Ordering::Release);
        Ok(())
    }

    /// Read one CQE (test only).
    pub fn test_read_cqe(&self, index: u32) -> Result<Cqe, Error> {
        let source = self.cq_pointer(index)?;
        let mut bytes = [0u8; 16];
        // SAFETY: the source is one 16-byte CQ slot.
        unsafe {
            core::ptr::copy_nonoverlapping(source, bytes.as_mut_ptr(), 16);
        }
        Ok(Cqe::decode(&bytes))
    }

    /// Publish a CQ head (test only).
    pub fn test_set_cq_head(&self, head: u32) -> Result<(), Error> {
        self.header()?.cq_head.store(head, Ordering::Release);
        Ok(())
    }

    /// The CQ overflow counter (test only).
    pub fn test_overflow(&self) -> Result<u64, Error> {
        Ok(self.header()?.cq_overflow.load(Ordering::Acquire))
    }
}

/// Resolve a handle to a kernel object and its table rights.
///
/// # Safety
///
/// `process` must be the live process calling into the ring.
unsafe fn resolve(process: *mut Process, handle_raw: u64) -> Result<(KernelObject, Rights), Error> {
    if process.is_null() {
        return Err(Error::Eperm);
    }
    let handle = Handle::from_raw(handle_raw);
    // SAFETY: the caller guarantees `process` is live; the helper locks the
    // table.
    unsafe { crate::process::resolve_handle_locked(process, handle) }
}

/// Run the ring self-tests. Returns `true` when every check passes.
pub fn self_test() -> bool {
    use crate::mm::address_space::AddressSpace;
    use crate::sync::WaitQueue;

    let Some(space) = AddressSpace::new_user() else {
        return false;
    };
    let mut process = Process {
        pid: 0,
        name: alloc::string::String::from("test"),
        address_space: space,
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
    let process_ptr: *mut Process = &mut process;
    let ring = match Ring::create(16, 32) {
        Ok(ring) => ring,
        Err(_) => return false,
    };
    let user_base = 0x3000_0000u64;
    let Some(base_address) = VirtAddr::try_new(user_base) else {
        return false;
    };
    // SAFETY: `process_ptr` points at the synthetic process above and no other
    // thread touches its address space.
    let mapped = unsafe {
        (*process_ptr).address_space.map_vmo(
            base_address,
            ring.physical_base(),
            ring.layout().size,
            Permissions::user_read_write(),
            Arc::clone(ring.vmo()),
        )
    };
    if mapped.is_err() {
        return false;
    }

    let mut passed = true;

    // --- Ordering: a batch of NOPs keeps user_data order ---
    for index in 0..8u32 {
        let sqe = Sqe {
            opcode: OP_NOP,
            user_data: 0x1000 + u64::from(index),
            ..Default::default()
        };
        passed &= ring.test_write_sqe(index, &sqe).is_ok();
    }
    passed &= ring.test_set_sq_tail(8).is_ok();
    passed &= ring.enter(process_ptr, 8, 8, 0) == Ok(8);
    for index in 0..8u32 {
        passed &= ring
            .test_read_cqe(index)
            .is_ok_and(|cqe| cqe.user_data == 0x1000 + u64::from(index) && cqe.result == 0);
    }
    passed &= ring.test_set_cq_head(8).is_ok();

    // --- Malformed corpus: every entry completes with a negative errno ---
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
    ];
    let mut tail = 8u32;
    for sqe in &bad {
        let slot = tail & ring.layout().sq_mask();
        passed &= ring.test_write_sqe(slot, sqe).is_ok();
        tail += 1;
    }
    passed &= ring.test_set_sq_tail(tail).is_ok();
    passed &= ring.enter(process_ptr, bad.len() as u64, 0, 0) == Ok(bad.len() as u64);
    for (index, sqe) in bad.iter().enumerate() {
        passed &= ring
            .test_read_cqe(8 + index as u32)
            .is_ok_and(|cqe| cqe.user_data == sqe.user_data && cqe.result < 0);
    }
    passed &= ring.test_set_cq_head(8 + bad.len() as u32).is_ok();

    // --- Full CQ: completions are dropped and counted ---
    let small = match Ring::create(4, 4) {
        Ok(ring) => ring,
        Err(_) => return false,
    };
    for index in 0..4u32 {
        let sqe = Sqe {
            opcode: OP_NOP,
            user_data: index as u64,
            ..Default::default()
        };
        passed &= small.test_write_sqe(index, &sqe).is_ok();
    }
    passed &= small.test_set_sq_tail(4).is_ok();
    passed &= small.enter(process_ptr, 4, 0, 0) == Ok(4);
    // The CQ is full. Submit four more without advancing the user head.
    for index in 0..4u32 {
        let sqe = Sqe {
            opcode: OP_NOP,
            user_data: 100 + u64::from(index),
            ..Default::default()
        };
        passed &= small.test_write_sqe(index, &sqe).is_ok();
    }
    passed &= small.test_set_sq_tail(8).is_ok();
    passed &= small.enter(process_ptr, 4, 0, 0) == Ok(4);
    passed &= small.test_overflow() == Ok(4);

    // --- Registered buffers are pinned and cannot be unmapped ---
    let buffer_vmo = match Vmo::create(8192) {
        Some(vmo) => Arc::new(vmo),
        None => return false,
    };
    let buffer_base = match buffer_vmo.physical_base() {
        Some(base) => base,
        None => return false,
    };
    let buffer_address = 0x4000_0000u64;
    let Some(buffer_virtual) = VirtAddr::try_new(buffer_address) else {
        return false;
    };
    // SAFETY: `process_ptr` points at the synthetic process above and no other
    // thread touches its address space.
    let buffer_mapped = unsafe {
        (*process_ptr).address_space.map_vmo(
            buffer_virtual,
            buffer_base,
            8192,
            Permissions::user_read_write(),
            Arc::clone(&buffer_vmo),
        )
    };
    passed &= buffer_mapped.is_ok();
    let descriptor = RingBuffer {
        addr: buffer_address,
        len: 8192,
    };
    passed &= ring.register(process_ptr, &[descriptor]).is_ok();
    // SAFETY: the synthetic process's address space is live and only this
    // thread is using it.
    let pinned = unsafe {
        (*process_ptr)
            .address_space
            .unmap(buffer_virtual, 8192)
            .is_err()
    };
    passed &= pinned;
    // The self-test owns both the pin and the mapping; release them explicitly.
    // SAFETY: as above.
    unsafe {
        (*process_ptr)
            .address_space
            .unpin_range(buffer_address, 8192);
    }
    // SAFETY: the pin was just removed and the mapping is still owned.
    passed &= unsafe {
        (*process_ptr)
            .address_space
            .unmap(buffer_virtual, 8192)
            .is_ok()
    };

    if passed {
        crate::kprintln!("QTEST: ring ok");
        crate::kprintln!("QTEST: ring malformed ok");
        crate::kprintln!("QTEST: ring overflow ok");
        crate::kprintln!("QTEST: ring register ok");
    }
    passed
}
