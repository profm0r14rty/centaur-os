# ADR-0052: A distinct errno for capability and policy denials

- Status: accepted
- Date: 2026-12-05

## Context

R5.2 scoped network capabilities and the spawn allowlist. A denied connect
returned `EPERM`, but `try_connect` also returned `EINVAL` for a socket in
`LISTEN`, so userland could not tell a policy denial from a malformed request.
The same `EINVAL` path masked the R5.2 socket-state regression that broke
`fetch` on `net-http` and `cfs-net`.

## Decision

- Add `Error::Ecapdenied` (errno 1000), outside the conventional errno range so
  it cannot collide with a future Linux value.
- Return it for a missing handle right, a net scope rule, a spawn allowlist
  entry, and a filesystem permission. Malformed requests stay `EINVAL`.
- Net tools print `permission denied by policy: net.remote <host>:<port>` or
  `net.listen <port>`; the launcher records the denied rule.
- `r5` checks that a scoped net connect returns `ECAPDENIED` and not `EINVAL`.

## Consequences

- Userland can distinguish "not allowed" from "bad argument" without parsing an
  operation-specific message.
- Errno 1000 is CentaurOS-specific. Tools that compare against Linux errno
  tables must treat it as a policy denial.
- A future audit should replace the remaining operation-specific `EPERM` sites
  (for example "only PID 1 may call this") with the same code where the cause is
  authority rather than ownership.
