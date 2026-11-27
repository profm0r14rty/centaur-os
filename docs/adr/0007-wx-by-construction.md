# ADR-0007: W^X by construction

* Status: accepted
* Date: 2026-11-27
* Phase: 3

## Context

A page that is both writable and executable lets an attacker turn a data
corruption into code execution. The x86-64 page-table entry has independent
writable and no-execute bits, so it is easy to encode `RWX` by combining two
otherwise harmless permission changes. Runtime validation catches mistakes
only after the mapping exists, and a bitflags API lets any caller write
`READ | WRITE | EXECUTE`.

## Decision

`centaur_mm::paging::Permissions` is a struct with **private fields** and a
closed set of constructors:

```text
kernel_code()        read + execute
kernel_read_only()   read
kernel_data()        read + write
device()             read + write, UC
framebuffer()        read + write, WC
user_read()          user read
user_read_write()    user read + write
user_read_execute()  user read + execute
```

There is no public setter, no `BitOr`, and no general `new(write, execute)`
constructor. A writable+executable value cannot be named. Every mapping entry
also debug-asserts the invariant, so an internal bug cannot bypass the type
system silently.

The kernel's direct-map alias of the kernel image is remapped read-only and
non-executable. Without that, the HHDM would be a writable alias of `.text` even
though no individual PTE is W+X. Code is executable only through the kernel
image mapping; data is writable only through mappings that are NX.

## Consequences

* A future JIT or module loader cannot request W+X from the existing API; it
  must add a new, explicitly reviewed constructor and its own security story.
* The kernel uses separate mappings for the image and the direct map, which
  costs a small number of split page-table entries at boot.
* User permission changes go through `PageTable::protect`, which also rejects a
  W+X request at runtime for defence in depth.
* Cache attributes travel with permissions, so a device mapping cannot
  accidentally inherit the framebuffer's write-combining policy.

## Alternatives considered

* **Reject W+X at map time only.** Rejected: the invalid intent is expressible,
  and every new call site must remember the check.
* **`bitflags` with a `WRITE | EXECUTE` combination.** Rejected: the type
  system permits the combination; a lint cannot see through runtime values.
* **One `enum` per mapping kind.** Rejected as too rigid for the combinations
  of user/kernel, read/write, execute, and cache policy; the closed constructor
  set gives the same guarantee with less pattern matching.
