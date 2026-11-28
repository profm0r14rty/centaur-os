# ADR 0026: Sockets are capabilities

Status: accepted (Phase 11, MG 11.4).

## Context

The kernel has a `Net` namespace (one interface, DHCP, DNS, ARP) and a TCP
stack. Applications need to create sockets without ambient access to the
device or to other processes' connections. CentaurOS already expresses
authority as unforgeable, rights-attenuated capabilities (ADR 0011), and the
manifest policy already has a `net` flag.

## Decision

A socket is a capability, created from a `Net` capability:

- `Net` is a marker object. The handle's rights (`CONNECT`, `ACCEPT`, `BIND`,
  `LISTEN`, `SEND`, `RECV`) are the authority. `net_acquire` creates the first
  `Net` handle for PID 1 only.
- `SocketCreate(net, SOCKET_KIND_TCP)` returns a new `Socket` capability.
  Sockets do not implicitly inherit the `Net` rights: the creator may `dup`
  and attenuate the socket handle before transferring it.
- Operations are syscalls (`SocketConnect`, `SocketBind`, `SocketListen`,
  `SocketAccept`, `SocketSend`, `SocketRecv`, `SocketClose`) and ring
  operations (`RING_OP_SOCKET_CONNECT/ACCEPT/SEND/RECV`). The ring path uses
  the same handlers and the same rights checks.
- `NetInfo`, `NetPing`, and `NetResolve` are `Net` operations, not socket
  operations: they expose or use the namespace rather than a connection.

The manifest `net = true` grant is turned into a `Net` capability transfer by
PID 1. A service line in `/etc/services` may carry the `net` token; init then
adds the capability to the child's transfer list and sets `CENTAUR_NET` to the
child-side handle index.

## Consequences

- A process with no `Net` handle cannot create a socket, and a process with a
  socket handle can do only what its rights allow. There is no global socket
  table keyed by PID.
- The kernel socket table is bounded at 32 entries and each entry has a 64 KiB
  send and receive ring. Creation fails with `ENFILE` when the table is full.
- Listening accepts one connection at a time: accepting moves the established
  connection into a new capability and installs a fresh passive socket on the
  same port. A concurrent second SYN is dropped until the first accept
  completes. This is documented and sufficient for chttpd; a backlog and
  per-connection demultiplexing are future work.
- Socket handles are returned as raw `u64` from `SocketCreate`/`SocketAccept`.
  The ring `SOCKET_ACCEPT` completion is an `i32`, so a transferred handle must
  fit; handles with generation zero and index below 32 do. A wider completion
  is a future ABI change.
- `SocketSend` and `SocketRecv` block in the kernel on a wait queue driven by
  the network service thread. The `centaurlib` async wrappers are awaitable but
  v1 executes the syscall inline; a non-blocking ring reactor is future work.

## Alternatives

- **One global socket namespace** (file-descriptor style): simpler, but grants
  ambient authority and makes revocation impossible without closing every
  duplicate.
- **Sockets as files**: would tie TCP state to the VFS and lose the per-socket
  rights mask; the VFS already has a capability-relative file object, and a
  socket is not seekable or persistent.
