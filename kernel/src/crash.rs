//! The preallocated crash record: a panic flight recorder that survives a
//! reboot.
//!
//! A panic must not allocate, take a general-purpose lock, or depend on the
//! filesystem's copy-on-write machinery. The kernel therefore reserves
//! [`CRASH_BYTES`] at the end of the block device, *outside* the CentaurFS
//! block range, during [`configure`]. The panic path formats a short report
//! and the last Hoofprint events into a static buffer and writes that buffer
//! straight to the reserved sectors with one best-effort device write.
//!
//! At the next boot [`configure`] reads the same sectors back and checks the
//! magic. The `crashlog` tool obtains the text through the `CrashRead` system
//! call; it never sees a filesystem path, so the record survives even if the
//! filesystem itself was the panic's victim.
//!
//! If the filesystem already spans the whole device, there is no safe tail to
//! reserve. Configuration then reports `false` and the panic path falls back to
//! serial and framebuffer output only. This is deliberate: silently corrupting
//! the filesystem to preserve a diagnostic would be worse than losing it.

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use centaur_abi::Error;
use centaur_block::BlockDevice;

use crate::sync::SyncUnsafeCell;

/// Magic at the start of a crash record.
pub const CRASH_MAGIC: &[u8; 8] = b"CHIRONCR";
/// On-disk format version.
pub const CRASH_VERSION: u32 = 1;
/// Bytes reserved for the record. Divides every supported device block size.
pub const CRASH_BYTES: usize = 16 * 1024;

/// Fixed record storage. This is BSS: it exists before the heap and remains
/// valid through any allocator failure.
static BUFFER: SyncUnsafeCell<[u8; CRASH_BYTES]> = SyncUnsafeCell::new([0; CRASH_BYTES]);

/// Device bytes used by the current record, or zero when none is present.
static RECORD_LEN: AtomicU32 = AtomicU32::new(0);
/// Set once [`configure`] installed a reserved region.
static CONFIGURED: AtomicBool = AtomicBool::new(false);

/// The reserved region.
#[derive(Clone, Copy)]
struct Region {
    device: &'static dyn BlockDevice,
    lba: u64,
}

static REGION: SyncUnsafeCell<Option<Region>> = SyncUnsafeCell::new(None);

/// Reserve and inspect the tail of `device`.
///
/// `fs_blocks` is the number of 4 KiB blocks CentaurFS owns. Returns `true`
/// when a record was found from a previous boot, and `false` both when the
/// area is fresh and when no tail can safely be reserved.
pub fn configure(device: &'static dyn BlockDevice, fs_blocks: u64) -> bool {
    let block_size = device.block_size();
    if block_size == 0 || !CRASH_BYTES.is_multiple_of(block_size) {
        return false;
    }
    let device_bytes = device.capacity_bytes();
    // Keep one 4 KiB gap so a filesystem that rounds its block count cannot
    // have its last block aliased by the record.
    let fs_bytes = fs_blocks.saturating_mul(4096).saturating_add(4096);
    if device_bytes < fs_bytes.saturating_add(CRASH_BYTES as u64) {
        return false;
    }
    let lba = device.block_count() - (CRASH_BYTES / block_size) as u64;
    let region = Region { device, lba };
    // SAFETY: configuration runs once on the boot CPU before userland or a
    // second CPU can observe `CONFIGURED`.
    unsafe { *REGION.get() = Some(region) };
    CONFIGURED.store(true, Ordering::Release);

    // Load an existing record into the static buffer so `CrashRead` works
    // before (and without) another panic.
    // SAFETY: the buffer is a live static array and no writer is active.
    let buffer = unsafe { &mut *BUFFER.get() };
    buffer.fill(0);
    if device.read_blocks(lba, buffer).is_err() {
        return false;
    }
    if buffer[..8] != *CRASH_MAGIC {
        return false;
    }
    let length = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(CRASH_BYTES)
        .min(CRASH_BYTES);
    if length < 24 {
        return false;
    }
    RECORD_LEN.store(length as u32, Ordering::Release);
    true
}

/// Whether a crash record from a previous boot is available.
pub fn present() -> bool {
    RECORD_LEN.load(Ordering::Acquire) != 0
}

/// Copy the crash record into `output`, returning its length.
///
/// The copy is bounded by `output.len()`; a short buffer receives the prefix and
/// the return value is the number of bytes actually copied. Zero means no
/// record.
pub fn read_into(output: &mut [u8]) -> usize {
    let length = RECORD_LEN.load(Ordering::Acquire) as usize;
    if length == 0 {
        return 0;
    }
    let count = length.min(output.len());
    // SAFETY: the buffer is a static array and this is a read; the panic writer
    // has already stopped the machine, and a normal boot has no concurrent
    // writer.
    let source = unsafe { &*BUFFER.get() };
    output[..count].copy_from_slice(&source[..count]);
    count
}

/// Format and persist the panic report. Best-effort: every failure is ignored.
///
/// Called only from the panic path after the other CPUs have been stopped and
/// interrupts are disabled. It formats into the static buffer, writes one
/// contiguous device range, and marks the record valid for the next boot.
pub fn capture(info: &core::panic::PanicInfo<'_>) {
    if !CONFIGURED.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: the panic path is single-threaded on this CPU and all other CPUs
    // are stopped; the buffer is static.
    let buffer = unsafe { &mut *BUFFER.get() };
    buffer.fill(0);
    let mut writer = FixedWriter::new(buffer);
    let _ = write_header(&mut writer, info);
    let _ = crate::hoofprint::dump_panic(&mut writer, 64);
    let length = writer.len();
    RECORD_LEN.store(length as u32, Ordering::Release);
    // SAFETY: `REGION` is installed before userland starts and is read-only
    // afterwards.
    let region = unsafe { (*REGION.get()).as_ref().copied() };
    let Some(region) = region else {
        return;
    };
    // One best-effort write of the whole reserved area. The driver may use its
    // own lock, but the panic path has already frozen every other CPU, so the
    // lock is uncontended and the write cannot block indefinitely.
    let _ = region.device.write_blocks(region.lba, buffer);
    let _ = region.device.flush();
}

/// Write the textual header and metadata.
fn write_header<W: fmt::Write>(writer: &mut W, info: &core::panic::PanicInfo<'_>) -> fmt::Result {
    writeln!(writer, "CHIRONCRASH")?;
    writeln!(writer, "version={CRASH_VERSION}")?;
    writeln!(writer, "tsc_hz={}", crate::timer::tsc_hz())?;
    writeln!(writer, "cpu={}", crate::percpu::cpu_index())?;
    writeln!(writer, "panic={}", info.message())?;
    if let Some(location) = info.location() {
        writeln!(
            writer,
            "location={}:{}:{}",
            location.file(),
            location.line(),
            location.column()
        )?;
    }
    Ok(())
}

/// A `fmt::Write` over the fixed crash buffer.
struct FixedWriter<'a> {
    buffer: &'a mut [u8],
    cursor: usize,
}

impl<'a> FixedWriter<'a> {
    fn new(buffer: &'a mut [u8]) -> Self {
        Self { buffer, cursor: 0 }
    }

    fn len(&self) -> usize {
        self.cursor
    }
}

impl fmt::Write for FixedWriter<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let bytes = text.as_bytes();
        let remaining = self.buffer.len().saturating_sub(self.cursor);
        if bytes.len() > remaining {
            return Err(fmt::Error);
        }
        self.buffer[self.cursor..self.cursor + bytes.len()].copy_from_slice(bytes);
        self.cursor += bytes.len();
        Ok(())
    }
}

/// Return the crash record length and copy it through a caller-provided slice.
///
/// This is the `CrashRead` helper used by the syscall layer after it has
/// checked the trace capability.
pub fn read_record(output: &mut [u8]) -> Result<usize, Error> {
    if !present() {
        return Ok(0);
    }
    Ok(read_into(output))
}
