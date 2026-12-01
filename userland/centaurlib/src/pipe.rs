//! Pipe creation helper.

use crate::error::Result;
use crate::sys;

/// The two capability ends of a newly created pipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipePair {
    /// Read end (`READ|DUP|TRANSFER`).
    pub read: u64,
    /// Write end (`WRITE|DUP|TRANSFER`).
    pub write: u64,
}

/// Create a pipe with a 64 KiB kernel ring.
pub fn create() -> Result<PipePair> {
    let mut handles = [0u64; 2];
    crate::error::check(sys::pipe_create(&mut handles))?;
    Ok(PipePair {
        read: handles[0],
        write: handles[1],
    })
}
