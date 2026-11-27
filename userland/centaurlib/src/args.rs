//! `argv` and `envp` parsed from the initial process stack.
//!
//! The kernel lays out `argc`, the `argv` pointer array, a null terminator, the
//! `envp` pointer array, a null terminator, and the auxiliary vector at `RSP`.
//! The strings themselves live above the control block. The stack is immutable
//! for the process lifetime, so the parsed views may be `'static`.

use core::sync::atomic::{AtomicU64, Ordering};

/// Maximum bytes scanned in one stack string; a malformed stack cannot make us
/// read forever.
const MAX_STRING: usize = 4096;

static ARGC: AtomicU64 = AtomicU64::new(0);
static ARGV: AtomicU64 = AtomicU64::new(0);
static ENVP: AtomicU64 = AtomicU64::new(0);

/// Record the initial stack pointer. Must be called exactly once, first thing in
/// `_start`.
///
/// # Safety
///
/// `stack_pointer` must point at the `argc` word of a kernel-built initial user
/// stack, and that memory must stay mapped and unmodified for the process.
pub unsafe fn init(stack_pointer: u64) {
    // SAFETY: the caller guarantees the kernel layout.
    let argc = unsafe { (stack_pointer as *const u64).read() };
    let argv = stack_pointer.wrapping_add(8);
    let envp = argv.wrapping_add((argc.wrapping_add(1)).wrapping_mul(8));
    ARGC.store(argc, Ordering::Relaxed);
    ARGV.store(argv, Ordering::Relaxed);
    ENVP.store(envp, Ordering::Relaxed);
}

/// The argument vector.
#[derive(Clone, Copy)]
pub struct Args {
    count: usize,
    pointers: u64,
}

impl Args {
    /// Number of arguments, including the program name.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether there are no arguments.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Argument `index` as raw bytes.
    pub fn get(&self, index: usize) -> Option<&'static [u8]> {
        if index >= self.count {
            return None;
        }
        // SAFETY: `pointers` is the immutable stack `argv` array with `count`
        // entries followed by a null terminator.
        let pointer = unsafe { (self.pointers as *const u64).add(index).read() };
        c_string(pointer)
    }

    /// Argument `index` as UTF-8, or `None` when absent or invalid.
    pub fn get_str(&self, index: usize) -> Option<&'static str> {
        core::str::from_utf8(self.get(index)?).ok()
    }

    /// Iterate over every argument as raw bytes.
    pub fn iter(&self) -> impl Iterator<Item = &'static [u8]> + '_ {
        (0..self.count).filter_map(move |index| self.get(index))
    }
}

/// The process argument vector.
pub fn args() -> Args {
    Args {
        count: ARGC.load(Ordering::Relaxed) as usize,
        pointers: ARGV.load(Ordering::Relaxed),
    }
}

/// Argument `index` as UTF-8, or `None` when absent.
pub fn arg(index: usize) -> Option<&'static str> {
    args().get_str(index)
}

/// The program name (`argv[0]`), or `"?"`.
pub fn program_name() -> &'static str {
    args().get_str(0).unwrap_or("?")
}

/// Number of environment variables.
pub fn env_count() -> usize {
    let pointers = ENVP.load(Ordering::Relaxed);
    if pointers == 0 {
        return 0;
    }
    let mut count = 0usize;
    loop {
        // SAFETY: `envp` is a null-terminated pointer array on the initial
        // stack; the bound keeps a malformed vector from running away.
        let pointer = unsafe { (pointers as *const u64).add(count).read() };
        if pointer == 0 || count >= 1024 {
            return count;
        }
        count += 1;
    }
}

/// Look up `name` and return its value as raw bytes.
pub fn env_bytes(name: &str) -> Option<&'static [u8]> {
    let pointers = ENVP.load(Ordering::Relaxed);
    if pointers == 0 {
        return None;
    }
    for index in 0..env_count() {
        // SAFETY: bounded by `env_count`, which walked the same array.
        let pointer = unsafe { (pointers as *const u64).add(index).read() };
        let Some(entry) = c_string(pointer) else {
            continue;
        };
        let Some((key, value)) = split_env(entry) else {
            continue;
        };
        if key == name.as_bytes() {
            return Some(value);
        }
    }
    None
}

/// Look up `name` and return its UTF-8 value.
pub fn env(name: &str) -> Option<&'static str> {
    core::str::from_utf8(env_bytes(name)?).ok()
}

/// Every environment entry as UTF-8 `(key, value)` pairs.
pub fn env_all() -> alloc::vec::Vec<(alloc::string::String, alloc::string::String)> {
    use alloc::string::String;
    let mut entries = alloc::vec::Vec::new();
    let pointers = ENVP.load(Ordering::Relaxed);
    if pointers == 0 {
        return entries;
    }
    for index in 0..env_count() {
        // SAFETY: bounded by `env_count`, which walked the same array.
        let pointer = unsafe { (pointers as *const u64).add(index).read() };
        let Some(entry) = c_string(pointer) else {
            continue;
        };
        let Some((key, value)) = split_env(entry) else {
            continue;
        };
        if let (Ok(key), Ok(value)) = (core::str::from_utf8(key), core::str::from_utf8(value)) {
            entries.push((String::from(key), String::from(value)));
        }
    }
    entries
}

/// Look up `name` as a decimal `u64`.
pub fn env_u64(name: &str) -> Option<u64> {
    core::str::from_utf8(env_bytes(name)?).ok()?.parse().ok()
}

/// Split a `KEY=VALUE` environment entry.
fn split_env(entry: &'static [u8]) -> Option<(&'static [u8], &'static [u8])> {
    let separator = entry.iter().position(|byte| *byte == b'=')?;
    Some((&entry[..separator], &entry[separator + 1..]))
}

/// Read a NUL-terminated C string from the initial stack.
fn c_string(pointer: u64) -> Option<&'static [u8]> {
    if pointer == 0 {
        return None;
    }
    let mut length = 0usize;
    loop {
        if length >= MAX_STRING {
            return None;
        }
        // SAFETY: the initial stack is mapped; `MAX_STRING` bounds the scan.
        let byte = unsafe { ((pointer as *const u8).add(length)).read() };
        if byte == 0 {
            break;
        }
        length += 1;
    }
    // SAFETY: the bytes up to the NUL are mapped and immutable for the process.
    Some(unsafe { core::slice::from_raw_parts(pointer as *const u8, length) })
}
