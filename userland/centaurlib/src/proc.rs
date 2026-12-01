//! Process creation from an executable file.
//!
//! The kernel spawns from an executable VMO, so this module reads the program,
//! copies it into a VMO, and passes a [`SpawnInfo`] record with arguments,
//! environment variables, and explicitly transferred capabilities.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use centaur_abi::{CapTransfer, SpawnInfo};

use crate::args;
use crate::error::{check, Error, Result};
use crate::fs::File;
use crate::sys;

/// A spawned child process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Child {
    /// Process id.
    pub pid: u64,
    /// Handle with `WAIT|KILL` rights in this process.
    pub handle: u64,
}

impl Child {
    /// Wait for the child to exit and reap it.
    pub fn wait(self) -> Result<i32> {
        let status = check(sys::wait_process(self.handle))?;
        let _ = sys::cap_drop(self.handle);
        Ok(status as i32)
    }

    /// Force-terminate the child.
    pub fn kill(self) -> Result<()> {
        check(sys::kill(self.handle))?;
        let _ = sys::cap_drop(self.handle);
        Ok(())
    }
}

/// Largest executable accepted by [`spawn`].
pub const MAX_IMAGE: usize = 16 * 1024 * 1024;

/// Whether the process `pid` is a zombie (exited, awaiting reaping).
///
/// This is a read-only scan of the kernel process table, used by the shell to
/// stop draining a capture channel once the child has exited.
pub fn is_zombie(pid: u64) -> bool {
    let count = sys::process_count();
    if count <= 0 {
        return true;
    }
    let mut buffer = [0u8; 256];
    for index in 0..count as u64 {
        let result = sys::process_info(index, &mut buffer);
        if result < 16 {
            continue;
        }
        let result = result as usize;
        let candidate = u64::from_le_bytes([
            buffer[0], buffer[1], buffer[2], buffer[3], buffer[4], buffer[5], buffer[6], buffer[7],
        ]);
        if candidate != pid {
            continue;
        }
        let state = u32::from_le_bytes([buffer[8], buffer[9], buffer[10], buffer[11]]);
        let _ = result;
        return state == centaur_abi::PROCESS_STATE_ZOMBIE;
    }
    true
}

/// Read `path` relative to `root`, then spawn it with `args`, `env`, and caps.
///
/// The child's handle table starts empty, so the capabilities in `caps` occupy
/// indices `0..caps.len()` in order. Callers conventionally pass the log
/// endpoint first, then the root directory, then service-specific handles, and
/// advertise the indices through environment variables such as
/// `CENTAUR_LOG=0`.
pub fn spawn(
    root: u64,
    path: &str,
    args: &[&str],
    env: &[(&str, &str)],
    caps: &[CapTransfer],
) -> Result<Child> {
    spawn_with_cap(root, path, args, env, caps, 0, "")
}

/// Spawn with an explicit program-spawn capability and the path it authorises.
///
/// Non-PID-1 callers must use this form; the kernel refuses a spawn without a
/// `Spawn` capability and checks `program` against its allowlist.
pub fn spawn_with_cap(
    root: u64,
    path: &str,
    args: &[&str],
    env: &[(&str, &str)],
    caps: &[CapTransfer],
    spawn_cap: u64,
    program: &str,
) -> Result<Child> {
    // Stream the executable into its VMO in bounded chunks. Reading the whole
    // image into the caller's heap would tie up megabytes per spawn and leak
    // pages until the address space dies.
    let file = File::open(root, path)?;
    let size = file.stat()?.size;
    if size == 0 || size as usize > MAX_IMAGE {
        return Err(Error::EINVAL);
    }
    let vmo = check(sys::vmo_create(size, 0))? as u64;
    let mut chunk = [0u8; 8 * 1024];
    let mut offset = 0u64;
    while offset < size {
        let want = ((size - offset) as usize).min(chunk.len());
        let count = match file.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) => {
                let _ = sys::cap_drop(vmo);
                return Err(error);
            }
        };
        let written = sys::vmo_write(vmo, offset, &chunk[..count]);
        if written != count as i64 {
            let _ = sys::cap_drop(vmo);
            return Err(if written < 0 {
                Error::from_ret(written)
            } else {
                Error::EIO
            });
        }
        offset += count as u64;
    }
    if offset != size {
        let _ = sys::cap_drop(vmo);
        return Err(Error::EIO);
    }

    let args_bytes = join_strings(args)?;
    let env_bytes = join_pairs(env)?;
    let mut handle: u64 = 0;
    let info = SpawnInfo {
        caps: caps.as_ptr() as u64,
        caps_len: caps.len() as u64,
        args: args_bytes.as_ptr() as u64,
        args_len: args_bytes.len() as u64,
        env: env_bytes.as_ptr() as u64,
        env_len: env_bytes.len() as u64,
        out_handle: &mut handle as *mut u64 as u64,
        spawn_cap,
        program: if program.is_empty() {
            0
        } else {
            program.as_ptr() as u64
        },
        program_len: program.len() as u64,
    };
    let result = sys::proc_spawn(vmo, &info);
    let _ = sys::cap_drop(vmo);
    let pid = check(result)? as u64;
    Ok(Child { pid, handle })
}

/// Optional pipe ends a child should see as stdin/stdout/stderr.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stdio {
    /// Read end advertised as `CENTAUR_STDIN`.
    pub stdin: Option<u64>,
    /// Write end advertised as `CENTAUR_STDOUT`.
    pub stdout: Option<u64>,
    /// Write end advertised as `CENTAUR_STDERR`.
    pub stderr: Option<u64>,
}

/// Spawn with `spawn_with_cap`, adding pipe ends and their environment
/// variables.
///
/// The argument list mirrors `spawn_with_cap` plus the stdio record; a builder
/// type would add indirection for the shell's single call site.
#[allow(clippy::too_many_arguments)]
///
/// Each end must be a pipe handle with the matching right. The caps are copied
/// into the child (they are not moved), so the caller still owns its handles and
/// must drop its copy of a write end to let the child see EOF.
pub fn spawn_with_stdio(
    root: u64,
    path: &str,
    args: &[&str],
    env: &[(&str, &str)],
    caps: &[CapTransfer],
    spawn_cap: u64,
    program: &str,
    stdio: Stdio,
) -> Result<Child> {
    let mut all_caps: Vec<CapTransfer> = caps.to_vec();
    let mut extra: Vec<(&'static str, String)> = Vec::new();
    append_end(
        &mut all_caps,
        &mut extra,
        stdio.stdin,
        centaur_abi::RIGHT_READ,
        "CENTAUR_STDIN",
    )?;
    append_end(
        &mut all_caps,
        &mut extra,
        stdio.stdout,
        centaur_abi::RIGHT_WRITE,
        "CENTAUR_STDOUT",
    )?;
    append_end(
        &mut all_caps,
        &mut extra,
        stdio.stderr,
        centaur_abi::RIGHT_WRITE,
        "CENTAUR_STDERR",
    )?;

    let mut all_env: Vec<(&str, &str)> = env.to_vec();
    for (name, value) in &extra {
        all_env.push((name, value.as_str()));
    }
    spawn_with_cap(root, path, args, &all_env, &all_caps, spawn_cap, program)
}

/// Validate one stdio end and append it to the child's capability vector.
fn append_end(
    caps: &mut Vec<CapTransfer>,
    names: &mut Vec<(&'static str, String)>,
    handle: Option<u64>,
    required: u64,
    name: &'static str,
) -> Result<()> {
    let Some(handle) = handle else {
        return Ok(());
    };
    let info = sys::cap_info(handle);
    if info < 0 {
        return Err(Error::from_ret(info));
    }
    let info = info as u64;
    let kind = (info & 0xffff_ffff) as u32;
    let rights = info >> 32;
    if kind != centaur_abi::KIND_PIPE || rights & required == 0 {
        return Err(Error::EINVAL);
    }
    let index = caps.len() as u64;
    caps.push(CapTransfer {
        handle,
        rights: required | centaur_abi::RIGHT_TRANSFER,
    });
    names.push((name, format!("{index}")));
    Ok(())
}

/// Spawn a program from the process root.
pub fn spawn_from_root(
    path: &str,
    args: &[&str],
    env: &[(&str, &str)],
    caps: &[CapTransfer],
) -> Result<Child> {
    spawn(crate::fs::root_handle(), path, args, env, caps)
}

/// The index of `name` in this process's environment, if present.
pub fn env_handle(name: &str) -> Option<u64> {
    args::env_u64(name)
}

/// Join strings with NUL separators and a trailing NUL.
fn join_strings(strings: &[&str]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for string in strings {
        if string.as_bytes().contains(&0) {
            return Err(Error::EINVAL);
        }
        bytes.extend_from_slice(string.as_bytes());
        bytes.push(0);
    }
    Ok(bytes)
}

/// Join `KEY=VALUE` pairs with NUL separators and a trailing NUL.
fn join_pairs(pairs: &[(&str, &str)]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for (key, value) in pairs {
        if key.as_bytes().contains(&0) || value.as_bytes().contains(&0) {
            return Err(Error::EINVAL);
        }
        bytes.extend_from_slice(key.as_bytes());
        bytes.push(b'=');
        bytes.extend_from_slice(value.as_bytes());
        bytes.push(0);
    }
    Ok(bytes)
}

/// A convenience environment string.
pub fn env_string(key: &str, value: u64) -> String {
    let mut string = String::from(key);
    string.push('=');
    let mut digits = Vec::new();
    let mut value = value;
    if value == 0 {
        digits.push(b'0');
    }
    while value > 0 {
        digits.push(b'0' + (value % 10) as u8);
        value /= 10;
    }
    digits.reverse();
    for byte in digits {
        string.push(byte as char);
    }
    string
}
