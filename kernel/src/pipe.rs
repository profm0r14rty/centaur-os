//! Byte-stream pipes: two capability ends over one bounded FIFO.
//!
//! A [`Pipe`] owns the ring, the wait queues, and the per-direction
//! serialisation locks. Each side is a [`PipeEnd`] shared by every handle to
//! that side; when the last handle drops, that side is closed and both queues
//! are woken so blocked peers see EOF or `EPIPE`.
//!
//! Reads return one chunk, never a full caller buffer, and commit the pop only
//! after the user copy succeeds. Writers make progress in chunks and return the
//! count already transferred if a signal or peer close arrives later, so a
//! retried frame write cannot duplicate bytes.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use centaur_abi::Error;
use centaur_lock::{IrqSpinLock, WaitQueueState};
use centaur_pipe::Ring;

use crate::{sched, thread};

/// Largest number of bytes moved per lock acquisition.
pub const PIPE_CHUNK: usize = 4096;

/// The shared buffer and wake state behind both ends.
pub struct Pipe {
    ring: IrqSpinLock<Ring>,
    readers: IrqSpinLock<WaitQueueState>,
    writers: IrqSpinLock<WaitQueueState>,
    read_serial: IrqSpinLock<()>,
    read_closed: AtomicBool,
    write_closed: AtomicBool,
}

/// One capability end of a [`Pipe`].
pub struct PipeEnd {
    pipe: Arc<Pipe>,
    readable: bool,
}

impl Pipe {
    /// Create an empty pipe and its two ends.
    pub fn create() -> (Arc<PipeEnd>, Arc<PipeEnd>) {
        let pipe = Arc::new(Self {
            ring: IrqSpinLock::new(Ring::new()),
            readers: IrqSpinLock::new(WaitQueueState::new()),
            writers: IrqSpinLock::new(WaitQueueState::new()),
            read_serial: IrqSpinLock::new(()),
            read_closed: AtomicBool::new(false),
            write_closed: AtomicBool::new(false),
        });
        (
            Arc::new(PipeEnd {
                pipe: Arc::clone(&pipe),
                readable: true,
            }),
            Arc::new(PipeEnd {
                pipe,
                readable: false,
            }),
        )
    }

    /// Bytes of kernel storage this pipe keeps alive.
    pub fn accounted_bytes(&self) -> u64 {
        self.ring.lock().capacity() as u64
    }

    fn wake_one_reader(&self) {
        if let Some(id) = self.readers.lock().pop() {
            sched::wake(id);
        }
    }

    fn wake_one_writer(&self) {
        if let Some(id) = self.writers.lock().pop() {
            sched::wake(id);
        }
    }

    fn wake_all(&self) {
        let readers = self.readers.lock().drain();
        for id in readers {
            sched::wake(id);
        }
        let writers = self.writers.lock().drain();
        for id in writers {
            sched::wake(id);
        }
    }

    /// A reader was woken but is interrupted: pass the wake to a peer that can
    /// still make progress, otherwise the only wake token is lost.
    fn wake_reader_if_ready(&self) {
        let ready = !self.ring.lock().is_empty() || self.write_closed.load(Ordering::Acquire);
        if ready {
            self.wake_one_reader();
        }
    }

    /// A writer was woken but is interrupted: pass the wake to a peer.
    fn wake_writer_if_ready(&self) {
        let ready = self.ring.lock().space() > 0 || self.read_closed.load(Ordering::Acquire);
        if ready {
            self.wake_one_writer();
        }
    }
}

impl PipeEnd {
    /// Bytes of kernel storage this end keeps alive.
    pub fn accounted_bytes(&self) -> u64 {
        self.pipe.accounted_bytes()
    }

    /// Read at most `want` bytes into the caller's buffer through `copy`.
    ///
    /// The copy runs while the read-side serialisation lock is held, so a
    /// failed user copy never consumes or reorders bytes. Returns 0 at EOF.
    pub fn read_into<F>(&self, want: usize, mut copy: F) -> Result<usize, Error>
    where
        F: FnMut(&[u8]) -> Result<(), Error>,
    {
        if !self.readable {
            return Err(Error::Einval);
        }
        let want = want.min(PIPE_CHUNK);
        if want == 0 {
            return Ok(0);
        }
        let mut scratch = [0u8; PIPE_CHUNK];
        loop {
            let serial = self.pipe.read_serial.lock();
            let count = self.pipe.ring.lock().peek(&mut scratch[..want]);
            if count > 0 {
                // Hold `read_serial` across the copy so no other reader can
                // consume the peeked bytes before we commit the pop.
                copy(&scratch[..count])?;
                self.pipe.ring.lock().discard(count);
                drop(serial);
                self.pipe.wake_one_writer();
                return Ok(count);
            }
            if self.pipe.write_closed.load(Ordering::Acquire) {
                drop(serial);
                return Ok(0);
            }

            let id = thread::current_id();
            let mut registered = false;
            {
                let ring = self.pipe.ring.lock();
                if ring.is_empty() && !self.pipe.write_closed.load(Ordering::Acquire) {
                    self.pipe.readers.lock().push(id);
                    registered = true;
                }
            }
            if !registered {
                drop(serial);
                continue;
            }
            drop(serial);
            sched::block_current();
            self.pipe.readers.lock().remove(id);
            if thread::interrupted() {
                self.pipe.wake_reader_if_ready();
                return Err(Error::Eintr);
            }
        }
    }

    /// Write all of `data`, blocking while the ring is full.
    ///
    /// Returns the bytes accepted. A partial count is a normal result when the
    /// peer closes or the thread is interrupted after progress.
    pub fn write(&self, data: &[u8]) -> Result<usize, Error> {
        if self.readable {
            return Err(Error::Einval);
        }
        let mut written = 0usize;
        while written < data.len() {
            let mut progress = false;
            {
                let mut ring = self.pipe.ring.lock();
                if self.pipe.read_closed.load(Ordering::Acquire) {
                    return if written > 0 {
                        Ok(written)
                    } else {
                        Err(Error::Epipe)
                    };
                }
                if !ring.is_full() {
                    let count = ring.push(&data[written..]);
                    written += count;
                    progress = count > 0;
                }
            }
            if progress {
                self.pipe.wake_one_reader();
                continue;
            }

            let id = thread::current_id();
            let mut registered = false;
            {
                let ring = self.pipe.ring.lock();
                if ring.is_full() && !self.pipe.read_closed.load(Ordering::Acquire) {
                    self.pipe.writers.lock().push(id);
                    registered = true;
                }
            }
            if !registered {
                continue;
            }
            sched::block_current();
            self.pipe.writers.lock().remove(id);
            if thread::interrupted() {
                self.pipe.wake_writer_if_ready();
                return if written > 0 {
                    Ok(written)
                } else {
                    Err(Error::Eintr)
                };
            }
        }
        Ok(written)
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        if self.readable {
            self.pipe.read_closed.store(true, Ordering::Release);
        } else {
            self.pipe.write_closed.store(true, Ordering::Release);
        }
        // Wake both directions: readers blocked on an empty ring and writers
        // blocked on a full one must observe the close.
        self.pipe.wake_all();
    }
}
