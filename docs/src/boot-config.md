# Boot configuration (`/etc/boot.toml`)

Product images run `/bin/init` as PID 1. It reads `/etc/boot.toml`, applies the
console targets, starts the log service and configured services, then runs the
interactive shell. A missing or malformed file is not fatal: PID 1 prints the
error and uses the defaults below.

The parser is `centaur-bootcfg`, a host-tested `no_std` crate. It accepts a
small TOML subset: comments, `[console]`, `[shell]`, repeated `[[service]]`
tables, booleans, quoted strings, and single-line string arrays.

## Schema

```toml
[console]
serial = true
framebuffer = true

[shell]
# Phase 18 replaces autologin with a real login prompt.
autologin = true
# Restart the shell when it exits.
restart = true
path = "/bin/shell"

[[service]]
name = "chttpd"
path = "/bin/chttpd"
args = ["net"]
net = true
```

| Key | Default | Meaning |
| --- | --- | --- |
| `console.serial` | `true` | Keep COM1 enabled. |
| `console.framebuffer` | `true` | Keep the framebuffer text console enabled. |
| `shell.autologin` | `true` | Start the shell without a login prompt. |
| `shell.restart` | `true` | Restart the shell after it exits. |
| `shell.path` | `/bin/shell` | Absolute shell path. |
| `service.name` | required | Stable diagnostic name; must be unique. |
| `service.path` | required | Absolute executable path. |
| `service.args` | `[]` | Arguments passed to the service. |
| `service.net` | `false` | Pass the inherited network capability. |

If both console targets are `false`, PID 1 keeps serial enabled so the machine
is still diagnosable.

## Startup order

1. Read `/etc/boot.toml`.
2. Apply the console targets through `INFO_CONSOLE_SET` (PID 1 only).
3. Acquire the inherited network and trace capabilities.
4. Create the log channel and start `/bin/logd`.
5. Start every `[[service]]` without waiting for it to exit.
6. Create the shutdown and reboot signals and start two PID-1 monitor threads.
7. Spawn `/bin/shell` with the input capability and the program-spawn
   allowlist. The shell has no log endpoint, so the welcome banner and the first
   prompt reach serial and framebuffer synchronously; the kernel hands off the
   splash immediately before that prompt.
8. If the shell exits, restart it after 250 ms (unless `restart = false`).

The welcome banner is:

```text
CentaurOS 0.1.0 (Chiron) x86_64
build <git-short-hash> <date>
type help for a list of commands
```

The kernel version comes from `INFO_VERSION`; the build id is injected by
`xtask` at compile time.

## Power-off and reboot

The shell and PID 1 are different processes. `shutdown` and `reboot` are shell
builtins: they signal a PID-1 monitor thread through a capability handed over at
spawn time. The monitor calls `sync` and then the shutdown or reboot syscall,
which the kernel only permits for PID 1. External `/bin/shutdown` and
`/bin/reboot` still exist for scripts that run as PID 1, such as the test image.
