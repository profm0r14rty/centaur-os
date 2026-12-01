# ADR-0036: Manifest v2 grants with scoped network and spawn capabilities

- Status: accepted
- Date: 2026-12-01
- Phase: R5

## Context

Manifest policy was applied only by attenuating a root directory handle.
`net = true` and `spawn = true` were booleans carried in the grant record but
gave the child no narrower authority. That made a manifest promise broader than
the kernel could enforce.

## Decision

- Manifest v2 adds dotted grants: `fs.read`, `fs.write`, `net.remote`,
  `net.listen`, `spawn.programs`, and `trace`. The old flat keys remain aliases
  for compatibility.
- Every grant category has a required list and an `.optional` list. A denied
  required grant refuses the launch unless the manifest is `optional`; a denied
  optional grant reduces the grant and is logged.
- Policy v2 adds `net_remote`, `net_listen`, and `spawn_programs` to each rule.
  A requested remote rule is granted only when the policy has a prefix that
  contains it and the same port. An empty policy list with `net = true` keeps
  the legacy unrestricted rule.
- `centaur-net::policy` owns `Cidr`, `NetRule`, and prefix containment, so the
  parser and the kernel enforce the same meaning.
- A `Net` capability now carries a scope (`remote` rules, `listen` ports, or the
  legacy `any` flag). Sockets inherit the scope, and `connect`, `bind`,
  `listen`, and ICMP ping check it.
- A `Spawn` capability carries an allowlist of program paths (a trailing `/` is
  a directory prefix). Every non-PID-1 `proc_spawn` must present one, and the
  kernel checks the requested program before loading the VMO.
- The launcher opens a subtree directory capability for each granted read or
  write path, creates scoped net/spawn capabilities, and transfers only those.
  It never hands a child the bootstrap root.

## Consequences

The manifest request, the policy intersection, and the kernel check share one
rule type. A network app with `10.0.2.2:80` cannot connect to port 81 or another
host. A spawn-limited app cannot start `bin/cat` with a `bin/echo` capability.
The spawn check is path-based; it does not yet hash the executable bytes, so a
process that can already read arbitrary binaries and build a VMO is outside this
control. That residual risk is recorded in the threat model.

## Alternatives rejected

- Keeping `net`/`spawn` as booleans and relying on the launcher's good faith.
- A single global net namespace filtered only in userland.
- Per-syscall program-name checks with no capability object.
