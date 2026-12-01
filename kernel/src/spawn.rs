//! Program allowlists for the spawn capability.
//!
//! The launcher creates a `SpawnCap` from the attenuated manifest/policy
//! result. `proc_spawn` requires the handle for every non-PID-1 process and
//! checks the requested program before it loads anything. An entry ending in
//! `/` allows a directory prefix (`bin/`); every other entry is an exact path.

use alloc::string::String;
use alloc::vec::Vec;

/// A capability that permits spawning a bounded set of program paths.
#[derive(Debug)]
pub struct SpawnCap {
    programs: Vec<String>,
}

impl SpawnCap {
    /// Build a capability from path entries.
    pub fn new(programs: Vec<String>) -> Self {
        Self { programs }
    }

    /// Whether `program` is in this allowlist.
    ///
    /// A leading `/` is ignored on both sides so a manifest may write
    /// `/bin/echo` or `bin/echo` without changing the authority.
    pub fn allows(&self, program: &str) -> bool {
        let requested = program.strip_prefix('/').unwrap_or(program);
        self.programs.iter().any(|allowed| {
            let allowed = allowed.strip_prefix('/').unwrap_or(allowed);
            if allowed.ends_with('/') {
                requested.starts_with(allowed)
            } else {
                allowed == requested
            }
        })
    }
}
