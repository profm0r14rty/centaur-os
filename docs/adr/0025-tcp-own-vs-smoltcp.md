# ADR 0025: Own TCP rather than smoltcp

Status: accepted (Phase 11, MG 11.3).

## Context

MG 11.3 needs a TCP implementation with a handshake, both close directions,
TIME-WAIT, RST handling, MSS, a sliding window with cumulative ACKs, RFC 6298
retransmission timers, out-of-order reassembly, NewReno congestion control, and
delayed ACKs. The gate additionally requires a deterministic host simulation
with loss, duplication, reordering, and delay, and an in-kernel 10 MiB loopback
transfer with matching checksums.

Two options exist:

1. write a sans-I/O TCP core in `crates/centaur-net`, or
2. adopt smoltcp behind the same socket interface.

ADR 0004 restricts dependencies to `limine` and `bitflags` in kernel and
userland. smoltcp would add `managed`, `byteorder`, `bitflags`, `heapless`, and
`log` (plus its own `Instant` abstraction), i.e. a policy exception requiring
sign-off.

## Decision

Write our own TCP core. The deciding constraint is ADR 0004, not NIH. The
simulator must run exactly the code the kernel runs; smoltcp's `Instant`/device
adapters would still need a compatibility layer and a second test model.
smoltcp is mature, but it is also about 11k lines of new third-party code in
the trusted network path.

The implementation lives in `crates/centaur-net/src/tcp/`:

- `seq.rs`: modulo-2^32 arithmetic with a 1 GiB window bound.
- `segment.rs`: header/option codec, pseudo-header checksum.
- `ring.rs`: fixed-capacity send/receive byte rings.
- `mod.rs`: the 11-state connection, send/receive paths, NewReno, RTO, persist,
  delayed ACK, and Nagle.
- `sim.rs`: the seeded faulting link and byte-stream verifier (host tests).

Everything is `no_std`, has no `unsafe`, and has no new dependencies.

## Consequences

- We own the retransmission, window, and reassembly bugs. The mitigation is the
  per-step stream-prefix invariant in the simulator, a state-machine unit test
  matrix, parser fuzz targets, and the 10 MiB loopback gate.
- No SACK, timestamps/PAWS, window scaling, PMTU discovery, or keepalive. The
  receive window is capped at 65 535 bytes on the wire. These are recorded
  limitations, not silent omissions.
- TIME-WAIT holds a TCB for 60 s; the kernel socket table caps concurrent
  sockets at 32 and returns `EAGAIN` rather than panicking when all slots are
  closing.

## Fallback boundary

If the simulated-link suite cannot pass after two focused attempts on one
invariant, stop and report; never swap silently. Only `tcp/mod.rs` re-exports
`Socket`, `Config`, `State`, `Endpoint`, and `Stats`; nothing outside `tcp/`
names `seq`, `segment`, `ring`, `send`, or `recv`. A future
`feature = "tcp-smoltcp"` would implement the same signatures by mapping `Time`
to `smoltcp::time::Instant`, rings to `SocketBuffer`, and `poll_transmit` to
segment emission. The kernel, simulator driver, and conformance tests would be
unchanged. Enabling it requires an ADR amendment, sign-off, and the new
dependencies in `Cargo.toml`.
