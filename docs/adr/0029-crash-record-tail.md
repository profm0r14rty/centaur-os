# ADR 0029: Crash record in a reserved device tail

## Status

Accepted.

## Context

A panic dump must survive a reboot so the `crashlog` tool can show what happened.
Writing through CentaurFS from the panic handler is not acceptable: a write can
allocate tree nodes, take the filesystem lock, or depend on the very cache the
panic may have corrupted. The panic path has already stopped the other CPUs and
disabled interrupts, but it must not assume the allocator or a lock is healthy.

## Decision

- `mkdisk` formats CentaurFS over the first `capacity - 64 KiB` of the image
  and leaves the tail outside the filesystem.
- At boot the kernel checks that the device has at least one 4 KiB gap plus
  16 KiB beyond the filesystem's block count. If it does, it reserves the last
  16 KiB as the crash area. If the filesystem spans the whole device, no area
  is reserved and panic persistence is disabled; corrupting the filesystem to
  save a diagnostic would be worse.
- The panic path formats a text report (panic message, location, CPU, TSC
  frequency, and the newest Hoofprint events) into a static 16 KiB buffer and
  writes it directly to the reserved device blocks. There is no allocation and
  no filesystem lock. The write is best-effort.
- The `CrashRead` system call is gated by the tracing capability. The
  `crashlog` tool prints the record; a fresh boot prints `crashlog: no crash
  record` instead.
- CentaurFS mount accepts a superblock whose block count is smaller than the
  device's, so formatting a smaller filesystem on a larger image is valid. A
  filesystem cannot be grown by this mechanism.

## Consequences

- A crash record survives only on images created by the current `mkdisk`.
- The panic write bypasses the filesystem cache on purpose. The next boot sees
  the bytes because it mounts fresh.
- The reserved tail reduces usable space by 64 KiB. That is the cost of a
  durable post-mortem on a small image.
- The record is text. It is easy to read and validate without a second parser,
  and it tolerates partial writes.

## Alternatives considered

- **A preallocated CentaurFS file**: copy-on-write rewrites the extent map, so
  the panic path would need to update checksummed metadata. Rejected.
- **Serial only**: loses the record on reboot; the prompt explicitly requires a
  boot-time viewer.
- **A dedicated partition**: more correct at scale, but the current image
  layout and bootloader have no partition table managed by the kernel. The
  tail reservation is a smaller change and is verifiable by the qtest.
