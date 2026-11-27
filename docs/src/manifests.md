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
name = "hello"
version = "1.0.0"
role = "user"
optional = false
fs_read = ["/etc", "/bin"]
fs_write = ["/tmp"]
net = false
spawn = false
trace = false
args = ["--quiet"]
```

| Key | Type | Required | Meaning |
| --- | --- | --- | --- |
| `name` | string | yes | Non-empty application name. |
| `version` | string | yes | Exactly `major.minor.patch`, all decimal. |
| `role` | string | no | Policy role; defaults to `user`. |
| `optional` | bool | no | Start with fewer capabilities instead of refusing. |
| `fs_read` | string array | no | Requested read-only path prefixes. |
| `fs_write` | string array | no | Requested writable path prefixes. |
| `net` | bool | no | Requested network access. |
| `spawn` | bool | no | Requested permission to spawn processes. |
| `trace` | bool | no | Requested tracing access. |
| `args` | string array | no | Default arguments (services may override). |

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
default_spawn = false
default_trace = false

[role.user]
read = ["/etc", "/bin"]
write = ["/tmp"]
net = false
spawn = false
trace = false

[role.shell]
read = ["/", "/etc"]
write = ["/tmp"]
net = false
spawn = true
trace = false
```

Top-level keys are `default_read`, `default_write`, `default_net`,
`default_spawn`, and `default_trace`. Role keys are `read`, `write`, `net`,
`spawn`, and `trace`. Role names may contain ASCII letters, digits, `_`, and
`-`. A role without a table uses the defaults. Duplicate keys and unknown
tables are errors.

## Attenuation

The launcher computes:

```text
granted = requested AND policy
```

- A requested path is granted when it equals an allowed prefix or is below it.
  Prefix matching is component aware: `/etc` allows `/etc` and `/etc/motd`, but
  not `/etcetera`. `/` allows every absolute path.
- `net`, `spawn`, and `trace` are granted only when both the manifest and the
  rule say `true`.
- The granted read/write lists are the requested paths that policy allowed (in
  request order).

If any capability is denied:

| `optional` | Result |
| --- | --- |
| `false` | **Refused.** The app is not spawned and every denial is logged. |
| `true` | **Reduced.** The app starts with exactly the granted subset. |

Denials are structured as `(capability, requested)` pairs, for example
`read=/secret` or `spawn=true`. The host tests cover refusal, reduction, and
the subset property that granted paths are always a subset of requested paths.

## How init turns a grant into handles

CentaurOS has no per-path capability objects yet. Init therefore maps a grant
to the handles it transfers:

- read access → the root directory handle with `READ`;
- write access → the same handle with `READ|WRITE`;
- spawn/trace/net → reserved for future capability objects and currently
  reported only in the grant record.

This is an honest limitation: policy is enforced at *launch* by attenuating the
directory rights and by refusing over-requests, not by per-file checks on every
open. The ADR `0021-manifest-policy` records the plan for per-path capabilities.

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
