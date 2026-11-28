# Networking

CentaurOS has a small, self-contained TCP/IP stack. The protocol code lives in
the host-testable `centaur-net` crate; the kernel owns DMA, virtqueues,
interrupts, and the socket table. Nothing in the protocol crate contains
`unsafe`, and the only dependency is `proptest` for host tests.

```text
application    ping · ifconfig · fetch · ncat · chttpd
      │
      ▼
  socket capabilities (kernel)
      │
      ▼
 TCP · UDP · DHCP · DNS · ICMP          centaur-net (sans-I/O)
      │
      ▼
 IPv4 + routing table
      │
      ▼
 ARP ── Ethernet ── virtio-net          kernel driver
```

## Device layer

`virtio-net` uses two modern split virtqueues. Queue 0 receives, queue 1
transmits. Every buffer carries the 12-byte modern `virtio_net_hdr`; checksum
and segmentation offloads are deliberately **not** negotiated, so the wire code
in `centaur-net` is identical on the host and in the kernel. The driver reads
the MAC from device configuration, posts 32 two-kilobyte receive buffers, and
uses a wait queue woken by the MSI-X handler. Receive ring consumption happens
under the driver lock, never in interrupt context.

A transmit buffer is one physically contiguous `DmaBuffer`; a receive buffer is
recycled before the frame is dispatched, so a slow protocol path cannot starve
the device.

## Packet buffers

`centaur_net::buf::PacketBuf` is a byte buffer with reserved headroom and
tailroom. Headers are prepended and stripped by moving an offset, so payload
bytes are never copied. `PacketPool` recycles buffers for the receive path.
`RingBuf` (used by TCP) is a separate fixed-capacity stream ring.

## Ethernet and ARP

Ethernet II framing accepts any EtherType at or above `0x0600`; 802.3 length
fields are rejected. Frames are padded to the 60-byte minimum.

The ARP cache has 16 slots, per-entry timeouts, and evicts the entry closest to
expiry when full. Every received ARP packet updates the cache; requests for the
interface address are answered. Resolution is synchronous in the boot
self-tests and through the network service thereafter.

## IPv4, ICMP, UDP

The IPv4 parser validates the version, header length, total length, and header
checksum. Options are accepted but not generated. **Fragments are dropped** and
counted; reassembly is not implemented. The routing table has one interface, an
on-link prefix, and a default gateway.

ICMP implements echo request/reply only. QEMU user networking answers echoes to
the gateway (`10.0.2.2`) and DNS server (`10.0.2.3`), so `ping` is meaningful
under `-netdev user`.

UDP checksums are verified when non-zero and always generated; a DHCP client
before it owns an address uses the RFC 768 zero-checksum form. A bounded
`PortTable` assigns ephemeral ports and maps a port to a socket id.

## DHCP

The DHCP client is a pure state machine in `centaur-net`: DISCOVER, OFFER,
REQUEST, ACK, renewal at T1, rebinding at T2, and expiry. NAKs restart
discovery; retries are bounded. The kernel only performs the sends and installs
the lease (address, prefix, gateway, DNS, lease time).

QEMU user networking assigns `10.0.2.15/24`, gateway `10.0.2.2`, and DNS
`10.0.2.3` for a 24-hour lease.

## DNS

The stub resolver sends an A query over UDP, parses compressed responses with a
pointer-jump bound, and caches answers by lower-case name with their TTL. Only A
records are used; CNAME chains are skipped but not followed.

## TCP

`crates/centaur-net/src/tcp/` implements the RFC 9293 core:

- active and passive open, both FIN directions, TIME-WAIT, CLOSING, LAST-ACK;
- RST validation (SEQ must equal RCV.NXT) and challenge ACKs;
- MSS negotiation (1460 on a 1500-byte MTU), a sliding window, and cumulative
  ACKs with the standard window-update ordering rule;
- RFC 6298 RTO with Karn's algorithm, 1 s floor, 60 s cap, and exponential
  backoff; zero-window persist probes;
- out-of-order reassembly with a bounded run list, duplicate suppression, and a
  receive window that never shrinks;
- NewReno: three duplicate ACKs trigger fast retransmit, partial ACKs deflate
  and retransmit the next segment, and recovery exits on `recover`;
- 40 ms delayed ACKs (200 ms ceiling) and Nagle with `set_nagle(false)` as the
  opt-out.

The socket is sans-I/O. The caller supplies microseconds, feeds decoded
segments to `input`, drains `poll_transmit`, and calls `on_timer` at
`next_deadline`.

### Deterministic simulation

`tcp::sim` runs two sockets over a seeded link with configurable drop,
duplication, corruption, delay, and therefore reordering. Virtual time is a
`u64`; every step checks that the received bytes are a prefix of the generated
stream. The matrix covers a clean link, 5% loss, duplicates with jitter, a
chaos mix, a 536-byte MSS with wrapped sequence numbers, and random parameter
sets under proptest. The hard invariant is that the application never observes
loss, duplication, or reordering.

### In-kernel loopback gate

`cargo xtask qtest --case net-tcp` runs two sockets in the boot thread with no
NIC. Every segment is encoded as IPv4/TCP, parsed back (verifying the
checksum), and delivered to the peer. It transfers 10 MiB of a generated
pattern, checks every byte, computes an FNV-1a-64 digest, performs a graceful
close, and waits for TIME-WAIT to expire:

```
QTEST: tcp loopback ok bytes=10485760 fnv=0x50642ba506a22325 checksums=0 retransmits=0 segments=15368 states=Closed/Closed
```

## Sockets and capabilities

A `Net` capability (granted by a manifest) creates `Socket` capabilities with
attenuated rights. Socket operations are available both as syscalls and as ring
operations; `centaurlib` wraps them in blocking and async APIs. See
[Capabilities](./capabilities.md) and ADR 0026.

## Tools

- `ifconfig` prints the MAC, address, prefix, gateway, DNS, and counters.
- `ping` sends ICMP echoes through the socket path.
- `fetch` is an HTTP/1.1 GET client.
- `ncat` is a small TCP client/server.
- `chttpd` serves a page with live system information on port 80.

## Limits

No SACK, timestamps/PAWS, window scaling, PMTU discovery, IPv6, IP reassembly,
or checksum offload. TCP window scaling is not negotiated, so the wire window
is at most 65 535 bytes. TIME-WAIT lasts 60 s and the socket table holds 32
sockets.

## Tests

```
cargo test -p centaur-net
cargo xtask check
cargo xtask qtest --case net-arp
cargo xtask qtest --case net-stack
cargo xtask qtest --case net-tcp
cargo xtask qtest --case net-http
```

Fixture tests use packets captured from QEMU's slirp and a real recursive DNS
response. Fuzz targets cover Ethernet, ARP, IPv4, ICMP, UDP, DHCP, DNS, and TCP
segment parsing.

## Socket capabilities

`Net` is a capability; sockets are capabilities created from it. The manifest
`net = true` grant becomes a capability transfer, and a service line can carry
the `net` token:

```toml
# /etc/services
chttpd /bin/chttpd net
```

The child receives `CENTAUR_NET` with the child-side handle index. Operations
are syscalls and ring operations with the same rights checks; see ADR 0026.
Listening accepts one connection at a time: accept moves the established
connection into a new capability and leaves a fresh passive socket on the
port.

## Gate

```
cargo xtask qtest --case net-http
```

The host forwards `tcp::8080-:80`, waits for `QTEST: chttpd ready`, requests the
page through port 8080 and checks its content. In the same boot, `fetch`
retrieves `http://10.0.2.2:8090/hello` from a host-side server, `ping` echoes
the gateway, and `ifconfig` prints the DHCP lease.
