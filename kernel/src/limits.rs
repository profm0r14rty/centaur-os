//! Per-process resource limits.
//!
//! Limits are deliberately small constants: they bound a runaway process before
//! it can exhaust physical memory, the global thread table, or the socket
//! table. Every allocation path returns `ENOMEM` (or `EAGAIN` where blocking is
//! meaningful) instead of panicking.

/// Maximum live threads in one process.
pub const MAX_THREADS_PER_PROCESS: usize = 32;
/// Maximum live capability handles in one process.
pub const MAX_HANDLES_PER_PROCESS: usize = 256;
/// Maximum bytes of VMO storage referenced by one process's handles.
pub const MAX_VMO_BYTES_PER_PROCESS: u64 = 64 * 1024 * 1024;
/// Maximum bytes described by one process's VMAs.
pub const MAX_MAPPED_BYTES_PER_PROCESS: u64 = 256 * 1024 * 1024;
/// Maximum channel endpoints held by one process.
pub const MAX_CHANNELS_PER_PROCESS: usize = 32;
/// Maximum pipe endpoints held by one process.
pub const MAX_PIPES_PER_PROCESS: usize = 32;
/// Maximum bytes of pipe rings kept alive by one process.
pub const MAX_PIPE_BYTES_PER_PROCESS: u64 = 1024 * 1024;
/// Maximum sockets held by one process.
pub const MAX_SOCKETS_PER_PROCESS: usize = 16;
