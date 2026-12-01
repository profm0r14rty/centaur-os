# Manifest and policy reference

CentaurOS applications declare what they need; the system decides what they may
have. Both files use a deliberately small TOML subset implemented in
`centaur-manifest` (no tables in manifests, no integers or dates, no multi-line
strings, no inline tables).

## Manifest

A manifest is a flat list of `key = value` pairs. `#` starts a comment outside
a string. Strings use `"..."` with `\\`, `\"`, `\n`, `\r`, and `\t` escapes.
Arrays are single-line `["a", "b"]` lists of strings.

```toml
name = "alice-app"
version = "1.0.0"
role = "user"
optional = false
fs.read = ["/home/alice"]
fs.write.optional = ["/home/alice/tmp"]
net.remote = ["10.0.2.2:80"]
net.listen.optional = ["8080"]
spawn.programs = ["/bin/echo"]
trace = false
args = ["--quiet"]
```

| Key | Type | Required | Meaning |
| --- | --- | --- | --- |
| `name` | string | yes | Non-empty application name. |
| `version` | string | yes | Exactly `major.minor.patch`, all decimal. |
| `role` | string | no | Policy role; defaults to `user`. |
| `optional` | bool | no | Reduce required denials instead of refusing. |
| `fs.read` / `fs_read` | string array | no | Required read-only path prefixes. |
| `fs.read.optional` | string array | no | Read-only paths that may be dropped. |
| `fs.write` / `fs_write` | string array | no | Required writable path prefixes. |
| `fs.write.optional` | string array | no | Writable paths that may be dropped. |
| `net` | bool | no | Legacy coarse network request. |
| `net.remote` | string array | no | Required remote endpoints, `CIDR:port`. |
| `net.remote.optional` | string array | no | Remote endpoints that may be dropped. |
| `net.listen` | string array | no | Required listen ports. |
| `net.listen.optional` | string array | no | Listen ports that may be dropped. |
| `spawn` | bool | no | Legacy coarse spawn request. |
| `spawn.programs` | string array | no | Required programs; trailing `/` is a prefix. |
| `spawn.programs.optional` | string array | no | Programs that may be dropped. |
| `trace` | bool | no | Required tracing access. |
| `trace.optional` | bool | no | Tracing access that may be dropped. |
| `args` | string array | no | Default arguments (services may override). |

The flat `fs_read`/`fs_write` keys remain aliases for the required lists so an
older image keeps working. A trailing `/` in a spawn program allows a directory
prefix (`bin/`); every other entry is an exact path.

Unknown or duplicate keys are errors, as are malformed arrays, bad escapes, and
versions such as `1.0`. The parser never panics; the fuzz target
`manifest_parse` checks that.

## Policy

`/etc/policy.toml` defines the maximum any role may hold. It has top-level
defaults and optional `[role.<name>]` tables:

```toml
default_read = ["/public"]
default_write = []
default_net = false
default_net_remote = []
default_net_listen = []
default_spawn = false
default_spawn_programs = []
default_trace = false

[role.user]
read = ["/home/alice"]
write = ["/home/alice/tmp"]
net = true
net_remote = ["10.0.2.0/24:80"]
net_listen = []
spawn = true
spawn_programs = ["bin/echo"]
trace = false
```

Top-level keys are `default_read`, `default_write`, `default_net`,
`default_net_remote`, `default_net_listen`, `default_spawn`,
`default_spawn_programs`, and `default_trace`. Role keys are the same without
the `default_` prefix. Role names may contain ASCII letters, digits, `_`, and
`-`. A role without a table uses the defaults. Duplicate keys and unknown
tables are errors.

A remote rule is granted only when a policy rule has a CIDR that contains the
requested CIDR and the same port. A listen port must appear in the policy list.
An empty policy list with `net = true` keeps the legacy unrestricted meaning.
The same rule applies to spawn programs: an empty list with `spawn = true`
allows any program, otherwise the requested path must match an entry (exact, or
a prefix when the entry ends in `/`).

## Attenuation

The launcher computes:

```text
granted = requested AND policy
```

- A requested path is granted when it equals an allowed prefix or is below it.
  Prefix matching is component aware: `/etc` allows `/etc` and `/etc/motd`, but
  not `/etcetera`. `/` allows every absolute path.
- A remote endpoint is granted only when the policy contains its CIDR and port.
- A listen port is granted only when it appears in the policy list.
- A spawn program is granted only when it matches the policy allowlist.
- `trace` is granted only when both the manifest and the rule say `true`.
- The granted lists are the requested entries that policy allowed (in request
  order).

A denied **required** grant refuses the launch unless the manifest is
`optional`. A denied **optional** grant is left out and the app still starts;
the launcher logs every denial. If the manifest is `optional`, required denials
are reduced too.

| Grants denied | `optional` | Result |
| --- | --- | --- |
| any required | `false` | **Refused.** The app is not spawned. |
| any required | `true` | **Reduced.** The app starts with the granted subset. |
| only optional | either | **Reduced.** The app starts; denials are logged. |

Denials are structured as `(capability, requested)` pairs, for example
`read=/secret`, `net.remote=10.0.3.0/24:80`, or `spawn.program=bin/cat`.

## How init turns a grant into handles

Init opens a **subtree directory capability** for each granted path:

- read access → `open_at(root, path, OPEN_DIRECTORY, READ|DUP|TRANSFER)`;
- write access → the same with `WRITE`;
- read + write for the same path → one `READ|WRITE` capability, not two.

It creates a `Net` capability with exactly the granted remote and listen rules,
and a `Spawn` capability with exactly the granted programs. The child receives
only those handles; it never receives the bootstrap root. `trace` transfers the
existing `Trace` capability.

The kernel enforces the scope on every operation, so this is not a launch-time
suggestion. `open_at` cannot climb out of the subtree, a socket cannot connect
to an unlisted endpoint, and `proc_spawn` refuses a program outside the spawn
allowlist. See ADR-0035/0036 and the [capability cookbook](./capability-cookbook.md).

## Services

`/etc/services` is a space-separated list, one service per line:

```text
# name  path  [args...]
crasher /bin/crasher
shell   /bin/shell --interactive
```

Blank lines and `#` comments are ignored. Init spawns each service with:

| Child handle | Environment | Meaning |
| --- | --- | --- |
| 0 | `CENTAUR_LOG=0` | Shared log endpoint. |
| 1 | `CENTAUR_ROOT=1` | Attenuated root directory. |
| 2 | `CENTAUR_INPUT=2` | Input device (interactive shell only). |
| 3 | `CENTAUR_DONE=3` | Completion signal (interactive shell only). |

A service that exits is restarted with 50 ms, 100 ms, and 200 ms backoff, then
abandoned. `/etc/interactive` enables the shell service; `/etc/poweroff` makes
init perform the orderly shutdown path after the self-tests. Both files are
test hooks and are absent from a production image.
