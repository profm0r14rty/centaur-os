//! Typed and raw stream readers/writers over a pipe capability.
//!
//! A stream starts with a negotiation byte ([`Mode`]). A `StreamReader` strips
//! it and then either yields raw bytes or decoded [`Value`]s. A `StreamWriter`
//! latches the mode on its first write so it never mixes the two.
//!
//! These types own their buffer and mode latch, so they work on any pipe end,
//! not just the process's `CENTAUR_STDIN`/`CENTAUR_STDOUT`.

use alloc::vec::Vec;

use centaur_value::Value;
use centaur_wire::WireError;

use crate::error::{Error, Result};
use crate::sys;

pub use centaur_wire::Mode;

/// Largest number of values one `values` call will collect.
pub const MAX_VALUES: usize = centaur_wire::MAX_DECODED_NODES;

/// Map a wire error to a userland errno.
fn wire_error(error: WireError) -> Error {
    match error {
        WireError::TooLarge | WireError::TooDeep => Error::ERANGE,
        _ => Error::EINVAL,
    }
}

/// A buffered reader over one pipe read end.
pub struct StreamReader {
    handle: u64,
    pending: Vec<u8>,
    mode: Option<centaur_wire::Mode>,
    eof: bool,
    empty: bool,
}

impl StreamReader {
    /// Read from `handle`.
    pub fn new(handle: u64) -> Self {
        Self {
            handle,
            pending: Vec::new(),
            mode: None,
            eof: false,
            empty: false,
        }
    }

    /// A reader with no handle: every read is end-of-stream.
    pub fn empty() -> Self {
        Self {
            handle: 0,
            pending: Vec::new(),
            mode: Some(centaur_wire::Mode::Raw),
            eof: true,
            empty: true,
        }
    }

    /// The negotiated mode, reading the first byte if necessary.
    pub fn mode(&mut self) -> Result<centaur_wire::Mode> {
        if let Some(mode) = self.mode {
            return Ok(mode);
        }
        if self.empty {
            return Ok(centaur_wire::Mode::Raw);
        }
        let mut byte = [0u8; 1];
        loop {
            let count = sys::read(self.handle, &mut byte);
            if count == -4 {
                // EINTR: retry the one-byte mode read.
                continue;
            }
            if count < 0 {
                return Err(Error::from_ret(count));
            }
            if count == 0 {
                self.eof = true;
                self.mode = Some(centaur_wire::Mode::Raw);
                return Ok(centaur_wire::Mode::Raw);
            }
            let mode = centaur_wire::Mode::from_byte(byte[0]).map_err(|_| Error::EPROTO)?;
            self.mode = Some(mode);
            return Ok(mode);
        }
    }

    /// Read raw bytes, or `EPROTO` when the stream negotiated structured mode.
    pub fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        if self.mode()? != centaur_wire::Mode::Raw {
            return Err(Error::EPROTO);
        }
        if buffer.is_empty() || self.eof {
            return Ok(0);
        }
        let count = sys::read(self.handle, buffer);
        if count < 0 {
            return Err(Error::from_ret(count));
        }
        if count == 0 {
            self.eof = true;
            return Ok(0);
        }
        Ok(count as usize)
    }

    /// Read raw bytes until EOF, or `ERANGE` past `limit`.
    pub fn read_to_end(&mut self, limit: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let count = self.read(&mut buffer)?;
            if count == 0 {
                return Ok(out);
            }
            if out.len() + count > limit {
                return Err(Error::ERANGE);
            }
            out.extend_from_slice(&buffer[..count]);
        }
    }

    /// Decode the next value, or `None` at a clean end-of-stream.
    pub fn next_value(&mut self) -> Result<Option<Value>> {
        if self.mode()? != centaur_wire::Mode::Structured {
            return Err(Error::EPROTO);
        }
        loop {
            match centaur_wire::take_frame(&mut self.pending) {
                Ok(Some(value)) => return Ok(Some(value)),
                Ok(None) => {}
                Err(error) => return Err(wire_error(error)),
            }
            if self.eof {
                // An empty buffer is a clean end; anything left is a frame
                // cut in half by the writer.
                return if self.pending.is_empty() {
                    Ok(None)
                } else {
                    Err(Error::EPROTO)
                };
            }
            let mut buffer = [0u8; 4096];
            let count = sys::read(self.handle, &mut buffer);
            if count < 0 {
                return Err(Error::from_ret(count));
            }
            if count == 0 {
                self.eof = true;
                continue;
            }
            let count = count as usize;
            let cap = centaur_wire::MAX_FRAME_BYTES + centaur_wire::FRAME_HEADER + buffer.len();
            if self.pending.len() + count > cap {
                return Err(Error::ERANGE);
            }
            self.pending.extend_from_slice(&buffer[..count]);
        }
    }

    /// Collect at most `limit` values; `ERANGE` if the stream has more.
    pub fn values(&mut self, limit: usize) -> Result<Vec<Value>> {
        let mut values = Vec::new();
        while values.len() < limit {
            match self.next_value()? {
                Some(value) => values.push(value),
                None => return Ok(values),
            }
        }
        if self.next_value()?.is_some() {
            return Err(Error::ERANGE);
        }
        Ok(values)
    }
}

/// A writer over one pipe write end.
pub struct StreamWriter {
    handle: u64,
    mode: Option<centaur_wire::Mode>,
}

impl StreamWriter {
    /// Write to `handle`.
    pub const fn new(handle: u64) -> Self {
        Self { handle, mode: None }
    }

    /// The mode latched by the first write, if any.
    pub const fn mode(&self) -> Option<centaur_wire::Mode> {
        self.mode
    }

    /// Write raw bytes, negotiating raw mode on the first call.
    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.ensure(centaur_wire::Mode::Raw)?;
        write_all(self.handle, bytes)
    }

    /// Write one structured frame, negotiating structured mode if needed.
    pub fn emit(&mut self, value: &Value) -> Result<()> {
        self.ensure(centaur_wire::Mode::Structured)?;
        let frame = centaur_wire::encode_frame(value).map_err(wire_error)?;
        write_all(self.handle, &frame)
    }

    fn ensure(&mut self, mode: centaur_wire::Mode) -> Result<()> {
        match self.mode {
            Some(current) if current == mode => Ok(()),
            Some(_) => Err(Error::EPROTO),
            None => {
                write_all(self.handle, &[mode.byte()])?;
                self.mode = Some(mode);
                Ok(())
            }
        }
    }
}

/// Write all bytes to a handle, retrying short writes.
pub fn write_all(handle: u64, data: &[u8]) -> Result<()> {
    let mut offset = 0usize;
    while offset < data.len() {
        let count = sys::write(handle, &data[offset..]);
        if count < 0 {
            return Err(Error::from_ret(count));
        }
        if count == 0 {
            return Err(Error::EIO);
        }
        offset += count as usize;
    }
    Ok(())
}
