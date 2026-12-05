# ADR-0047: Product PID 1 is boot-config driven, with a PID-1 power broker

- Status: accepted
- Date: 2026-12-05

## Context

The test image's PID 1 is a self-test driver. The product needs a small init:
read configuration, start the log service and services, and run an interactive
shell. The kernel only permits PID 1 to call the shutdown and reboot syscalls,
but the shell is a child process, so a shell builtin cannot call them directly.

The boot configuration must also be testable without booting the kernel, and
the shell must be usable over both serial and the framebuffer.

## Decision

- `/etc/boot.toml` is parsed by a new `centaur-bootcfg` `no_std` crate. It
  supports `[console]`, `[shell]`, and repeated `[[service]]` tables only. A
  missing or malformed file is non-fatal and selects documented defaults.
- Product PID 1 applies `console.serial` and `console.framebuffer` through a new
  PID-1-only `INFO_CONSOLE_SET` query. The query rejects an empty mask with
  `EINVAL` and non-PID-1 callers with `EPERM`.
- PID 1 starts `/bin/logd`, starts configured services without waiting for
  them, then spawns `/bin/shell` with the input capability and a spawn
  allowlist. The shell deliberately receives no log endpoint: its banner and
  first prompt go straight to the kernel console, and the splash hands off
  immediately before the prompt.
- PID 1 creates two signal capabilities and two monitor threads. The shell
  receives the signal handles; `shutdown` and `reboot` are shell builtins that
  set the appropriate signal. The PID-1 thread then calls `sync` and the
  PID-1-only power syscall. The kernel enforcement stays unchanged.
- The shell prints the kernel version from `INFO_VERSION` plus a build id
  injected by xtask as `<git-short-hash> <date>`.
- The test image keeps its existing PID-1 self-test driver and `/etc/services`
  path. Product and test PID 1 are mutually exclusive compile-time modules.

## Consequences

- Product boot has no self-test markers and no qtest hooks, but a real shell
  prompt on serial and framebuffer.
- Boot policy is inspectable text and host-tested; a typo falls back to safe
  defaults instead of bricking the image.
- Power actions remain PID-1-only at the kernel boundary. The extra signal hop
  keeps that invariant while letting a child shell request them.
- The shell must be restarted by PID 1; an `exit` returns to the welcome banner
  rather than ending the machine.
- The console-set query is an ABI addition (ABI 16). It is a `Info` kind, not a
  new syscall number.
