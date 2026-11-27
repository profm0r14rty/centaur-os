//! Capability-relative files and directories.
//!
//! There is no global root path. Every open is relative to a directory
//! capability, and every [`File`]/[`Dir`] owns its capability until dropped.

use alloc::string::String;
use alloc::vec::Vec;

use centaur_abi::{
    DirEntryHeader, FileStat, FILE_KIND_DIRECTORY, OPEN_DIRECTORY, OPEN_READ, OPEN_WRITE,
    RIGHT_READ, RIGHT_WRITE, SEEK_SET,
};

use crate::error::{check, check_usize, Error, Result};
use crate::sys;

/// The root directory handle PID 1 receives from the kernel.
pub const BOOTSTRAP_ROOT: u64 = centaur_abi::BOOTSTRAP_ROOT_HANDLE;

/// A directory entry returned by [`Dir::next_entry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Inode number.
    pub ino: u64,
    /// File kind (`FILE_KIND_FILE` or `FILE_KIND_DIRECTORY`).
    pub kind: u32,
    /// Entry name (without a path).
    pub name: String,
}

impl Entry {
    /// Whether this is a directory.
    pub fn is_dir(&self) -> bool {
        self.kind == FILE_KIND_DIRECTORY
    }
}

/// An open file capability.
pub struct File {
    handle: u64,
    owns: bool,
}

/// A borrowed file capability that is not dropped on `Drop`.
impl File {
    /// Take ownership of `handle`.
    pub fn from_handle(handle: u64) -> Self {
        Self { handle, owns: true }
    }

    /// Borrow `handle` without taking ownership.
    pub fn borrow(handle: u64) -> Self {
        Self {
            handle,
            owns: false,
        }
    }

    /// Open `path` relative to `dir`.
    pub fn open_at(dir: u64, path: &[u8], flags: u32, rights: u64) -> Result<Self> {
        let handle = check(sys::open_at(dir, path, flags, rights))?;
        Ok(Self {
            handle: handle as u64,
            owns: true,
        })
    }

    /// Open a UTF-8 path for reading.
    pub fn open(dir: u64, path: &str) -> Result<Self> {
        Self::open_at(dir, path.as_bytes(), OPEN_READ, RIGHT_READ)
    }

    /// Open a UTF-8 path for writing, creating it if needed.
    pub fn create(dir: u64, path: &str) -> Result<Self> {
        Self::open_at(
            dir,
            path.as_bytes(),
            OPEN_WRITE | centaur_abi::OPEN_CREATE,
            RIGHT_WRITE,
        )
    }

    /// The raw handle.
    pub fn handle(&self) -> u64 {
        self.handle
    }

    /// Read up to `buffer.len()` bytes.
    pub fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        check_usize(sys::read(self.handle, buffer))
    }

    /// Write `data`; returns the byte count.
    pub fn write(&self, data: &[u8]) -> Result<usize> {
        check_usize(sys::write(self.handle, data))
    }

    /// Write all of `data`.
    pub fn write_all(&self, data: &[u8]) -> Result<()> {
        let mut written = 0;
        while written < data.len() {
            let count = self.write(&data[written..])?;
            if count == 0 {
                return Err(Error::EIO);
            }
            written += count;
        }
        Ok(())
    }

    /// Seek to an absolute byte offset.
    pub fn seek(&self, offset: u64) -> Result<u64> {
        let result = check(sys::seek(self.handle, offset as i64, SEEK_SET))?;
        Ok(result as u64)
    }

    /// Read file metadata.
    pub fn stat(&self) -> Result<FileStat> {
        let mut stat = FileStat::default();
        check(sys::stat(self.handle, &mut stat))?;
        Ok(stat)
    }

    /// File size in bytes.
    pub fn size(&self) -> Result<u64> {
        Ok(self.stat()?.size)
    }

    /// Read the whole file, at most `limit` bytes.
    pub fn read_to_end(&self, limit: usize) -> Result<Vec<u8>> {
        let expected = self.size().unwrap_or(0) as usize;
        let mut data = Vec::with_capacity(expected.min(limit));
        let mut chunk = [0u8; 4096];
        loop {
            let count = self.read(&mut chunk)?;
            if count == 0 {
                break;
            }
            if data.len() + count > limit {
                return Err(Error::ERANGE);
            }
            data.extend_from_slice(&chunk[..count]);
        }
        Ok(data)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        if self.owns {
            let _ = sys::cap_drop(self.handle);
        }
    }
}

/// An open directory capability.
pub struct Dir {
    handle: u64,
    owns: bool,
    cursor: u64,
    finished: bool,
}

impl Dir {
    /// Take ownership of a directory capability.
    pub fn from_handle(handle: u64) -> Self {
        Self {
            handle,
            owns: true,
            cursor: 0,
            finished: false,
        }
    }

    /// Borrow a directory capability.
    pub fn borrow(handle: u64) -> Self {
        Self {
            handle,
            owns: false,
            cursor: 0,
            finished: false,
        }
    }

    /// Open a subdirectory relative to `dir`.
    pub fn open_at(dir: u64, path: &[u8]) -> Result<Self> {
        let handle = check(sys::open_at(
            dir,
            path,
            OPEN_READ | OPEN_DIRECTORY,
            RIGHT_READ,
        ))?;
        Ok(Self {
            handle: handle as u64,
            owns: true,
            cursor: 0,
            finished: false,
        })
    }

    /// Open a UTF-8 subdirectory.
    pub fn open(dir: u64, path: &str) -> Result<Self> {
        Self::open_at(dir, path.as_bytes())
    }

    /// The raw handle.
    pub fn handle(&self) -> u64 {
        self.handle
    }

    /// Read the next entry, or `None` at end-of-directory.
    pub fn next_entry(&mut self) -> Result<Option<Entry>> {
        if self.finished {
            return Ok(None);
        }
        let mut buffer = [0u8; 4096];
        let cursor = check(sys::readdir(self.handle, self.cursor, &mut buffer))?;
        if cursor == 0 {
            self.finished = true;
            return Ok(None);
        }
        self.cursor = cursor as u64;
        let header_size = core::mem::size_of::<DirEntryHeader>();
        if buffer.len() < header_size {
            return Err(Error::EIO);
        }
        // SAFETY: the kernel wrote a `DirEntryHeader` at the start of the
        // buffer; the buffer is larger than the header.
        let header = unsafe { (buffer.as_ptr() as *const DirEntryHeader).read_unaligned() };
        let name_len = header.name_len as usize;
        let name_end = header_size.checked_add(name_len).ok_or(Error::EIO)?;
        if name_end > buffer.len() {
            return Err(Error::EIO);
        }
        let name = String::from_utf8_lossy(&buffer[header_size..name_end]).into_owned();
        Ok(Some(Entry {
            ino: header.ino,
            kind: header.kind,
            name,
        }))
    }

    /// Collect every remaining entry.
    pub fn read_entries(&mut self) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        while let Some(entry) = self.next_entry()? {
            entries.push(entry);
        }
        Ok(entries)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        if self.owns {
            let _ = sys::cap_drop(self.handle);
        }
    }
}

/// The directory capability this process should treat as its root.
///
/// Spawned programs receive it through `CENTAUR_ROOT`; PID 1 falls back to its
/// bootstrap handle.
pub fn root_handle() -> u64 {
    crate::args::env_u64("CENTAUR_ROOT").unwrap_or(BOOTSTRAP_ROOT)
}

/// Open a file relative to the process root.
pub fn open(path: &str) -> Result<File> {
    File::open(root_handle(), path)
}

/// Open a directory relative to the process root.
pub fn open_dir(path: &str) -> Result<Dir> {
    Dir::open(root_handle(), path)
}

/// Metadata for a path relative to the process root.
pub fn stat(path: &str) -> Result<FileStat> {
    let file = open(path)?;
    file.stat()
}
