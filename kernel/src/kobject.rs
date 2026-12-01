//! Kernel objects referenced by capability handles.
//!
//! A [`KernelObject`] is what a handle resolves to. Each variant holds an
//! `Arc` so a single object can be shared by many handles (and, for processes,
//! by the process registry). `Channel`, `File`, and `Socket` variants are added
//! later.

use alloc::sync::Arc;

use centaur_vfs::FileHandle;

use crate::channel::ChannelEnd;
use crate::input::InputDevice;
use crate::pipe::PipeEnd;
use crate::process::Process;
use crate::ring::Ring;
use crate::signal::Signal;
use crate::socket::{NetCap, SocketEntry};
use crate::spawn::SpawnCap;
use crate::thread::Thread;
use crate::vmo::Vmo;

/// Object kinds reported by `cap_info`.
pub const KIND_PROCESS: u32 = 0;
/// Object kind: a thread.
pub const KIND_THREAD: u32 = 1;
/// Object kind: a virtual memory object.
pub const KIND_VMO: u32 = 2;
/// Object kind: an input device.
pub const KIND_INPUT: u32 = 3;
/// Object kind: an open file or directory.
pub const KIND_FILE: u32 = 4;
/// Object kind: one endpoint of a bidirectional channel.
pub const KIND_CHANNEL: u32 = 5;
/// Object kind: a manual-reset signal/event.
pub const KIND_SIGNAL: u32 = 6;
/// Object kind: an asynchronous submission/completion ring.
pub const KIND_RING: u32 = 7;
/// Object kind: a network namespace capability.
pub const KIND_NET: u32 = 8;
/// Object kind: a socket.
pub const KIND_SOCKET: u32 = 9;
/// Object kind: the right to control and read Hoofprint traces.
pub const KIND_TRACE: u32 = 10;
/// Object kind: a bounded program-spawn allowlist.
pub const KIND_SPAWN: u32 = 11;
/// Object kind: one end of a byte-stream pipe.
pub const KIND_PIPE: u32 = 12;
/// A submission-queue poll grant for one ring.
pub const KIND_RINGPOLL: u32 = 13;

/// A marker object granting the tracing capability.
///
/// The authority is carried entirely by the handle's `Rights::TRACE` bit; the
/// object exists so the capability can be transferred and audited like any
/// other kernel object.
#[derive(Debug)]
pub struct TraceCap;

/// A marker object carrying the right to start one submission-queue poll
/// thread. The authority is the handle; `ring_setup` consumes it.
#[derive(Debug)]
pub struct RingPollCap;

/// A reference-counted kernel object behind a capability handle.
#[derive(Clone)]
pub enum KernelObject {
    /// A process.
    #[allow(dead_code)] // inner Arc is dereferenced by MG 5.5
    Process(Arc<Process>),
    /// A thread.
    #[allow(dead_code)] // inner Arc is dereferenced by MG 5.5
    Thread(Arc<Thread>),
    /// A virtual memory object.
    Vmo(Arc<Vmo>),
    /// An input device with a bounded event queue.
    Input(Arc<InputDevice>),
    /// An open file or directory handle.
    File(Arc<FileHandle>),
    /// One endpoint of a bidirectional channel.
    Channel(Arc<ChannelEnd>),
    /// A manual-reset signal/event object.
    Signal(Arc<Signal>),
    /// An asynchronous submission/completion ring.
    Ring(Arc<Ring>),
    /// The right to create sockets. The marker object carries no data; the
    /// authority lives in the handle's rights.
    #[allow(dead_code)]
    Net(Arc<NetCap>),
    /// One TCP socket.
    Socket(Arc<SocketEntry>),
    /// The right to control and read Hoofprint traces.
    #[allow(dead_code)] // the marker carries no data beyond its right
    Trace(Arc<TraceCap>),
    /// A bounded program-spawn allowlist.
    Spawn(Arc<SpawnCap>),
    /// One end of a byte-stream pipe.
    Pipe(Arc<PipeEnd>),
    /// The right to give one ring a submission-queue poll thread.
    #[allow(dead_code)] // the marker carries no data beyond its right
    RingPoll(Arc<RingPollCap>),
}

// SAFETY: each variant is an `Arc` whose pointee has a matching `unsafe impl`
// of `Send`/`Sync`; access is serialised by the owning process's lock.
unsafe impl Send for KernelObject {}
// SAFETY: see the `Send` impl above.
unsafe impl Sync for KernelObject {}

impl KernelObject {
    /// Bytes of VMO-backed storage this object keeps alive.
    pub fn accounted_bytes(&self) -> u64 {
        match self {
            KernelObject::Vmo(vmo) => vmo.size(),
            KernelObject::Ring(ring) => ring.vmo().size(),
            KernelObject::Pipe(pipe) => pipe.accounted_bytes(),
            _ => 0,
        }
    }

    /// The object kind (for `cap_info`).
    pub const fn kind(&self) -> u32 {
        match self {
            KernelObject::Process(_) => KIND_PROCESS,
            KernelObject::Thread(_) => KIND_THREAD,
            KernelObject::Vmo(_) => KIND_VMO,
            KernelObject::Input(_) => KIND_INPUT,
            KernelObject::File(_) => KIND_FILE,
            KernelObject::Channel(_) => KIND_CHANNEL,
            KernelObject::Signal(_) => KIND_SIGNAL,
            KernelObject::Ring(_) => KIND_RING,
            KernelObject::Net(_) => KIND_NET,
            KernelObject::Socket(_) => KIND_SOCKET,
            KernelObject::Trace(_) => KIND_TRACE,
            KernelObject::Spawn(_) => KIND_SPAWN,
            KernelObject::Pipe(_) => KIND_PIPE,
            KernelObject::RingPoll(_) => KIND_RINGPOLL,
        }
    }
}
