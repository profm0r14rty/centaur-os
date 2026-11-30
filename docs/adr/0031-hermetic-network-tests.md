# ADR 0031: Hermetic network tests and repeatable flake evidence

## Status

Accepted.

## Context

The `net-stack` boot test used the DNS server that QEMU's user-mode network
hands out over DHCP (`10.0.2.3`). That server forwards to whatever resolver the
host uses, so the test silently depended on the internet, on the host's DNS
configuration, and on an external answer for a public name. It could pass on a
developer laptop and fail in an offline CI container, or change answer and
fail for reasons unrelated to CentaurOS.

Boot tests are also timing-sensitive. A single green run does not distinguish a
deterministic pass from a 90% pass, and a failure that leaves only a serial log
makes the ordering bug hard to reconstruct.

## Decision

- `xtask` starts a UDP DNS server on `127.0.0.1:5353` for the duration of the
  `net-stack` case. It answers a fixed zone of `.test` names (RFC 6761) with
  TEST-NET-1 addresses and returns NXDOMAIN for everything else.
- QEMU user networking maps guest `10.0.2.2` to host loopback. The kernel has a
  test-only resolver override, set by the `qtest-net-stack` build, so the query
  goes to `10.0.2.2:5353`. Without the override the DHCP server on port 53 is
  used, which is the production path.
- The harness requires the local server to have answered at least one query,
  so falling back to a real resolver fails the case.
- `qtest --repeat N` runs a case N times, continues after failures to measure a
  rate, and prints a per-case table. A single case builds once and reuses the
  image for the remaining iterations, so host compilation load cannot perturb
  the next boot.
- Every run is appended to `target/qtest-report.json` and a JUnit XML file.
  A failing iteration archives the serial log, the Hoofprint lines from it, the
  exact QEMU command line, and a summary under
  `target/qtest-failures/<case>-<timestamp>/`.
- Each workflow build/test step is an `xtask` command so local and remote CI
  execute the same code.

## Consequences

- The network test is deterministic and offline; it still exercises the real
  DHCP client, ARP, IPv4, UDP, and DNS parser/serialiser in the guest.
- A public-name lookup is no longer tested in `qtest`. That is intentional:
  `centaur-net`'s DNS parser has host tests with captured public responses,
  and the boot test only needs to prove the integration path.
- `--repeat` multiplies wall-clock time linearly. The long five-minute
  `sysfuzz` and `soak` cases are still run as dedicated gates rather than
  repeated in the default sweep.
- The reports use a small hand-written serialiser because `xtask` deliberately
  has no third-party dependencies. The JSON schema is versioned (`schema: 1`).
