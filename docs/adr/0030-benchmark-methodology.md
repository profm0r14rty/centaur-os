# ADR 0030: Benchmark methodology and statistical reporting

## Status

Accepted.

## Context

Microbenchmarks are easy to misread when the harness hides the accelerator,
CPU model, QEMU version, run count, or the statistic it reports. A single TCG
number can look like a regression against a KVM number. Boot time is measured
twice for a reason: the guest TSC gives a stable monotonic timestamp, while the
host wall clock captures firmware and bootloader time that the guest cannot see.

## Decision

- `cargo xtask bench` runs every measurement `--runs N` times (default 3).
- For each metric it reports the median and the nearest-rank p99 across runs,
  together with the raw samples in JSON.
- The report records KVM on/off, the host CPU model, the QEMU version, the
  in-guest TSC frequency, and the run count.
- Benchmarks boot headless UEFI, one vCPU, `-M q35`, 512 MiB, with
  `isa-debug-exit` so a benchmark build terminates deterministically.
- The privileged build (`qtest-bench`) measures demand-zero page-fault latency
  and the disabled/enabled Hoofprint cost. The userland `bench` tool measures
  null syscalls, context switches, ring NOPs, VMO touches, and CFS I/O. The
  in-kernel TCP loopback is a separate `qtest-net-tcp` boot.
- `--update-docs` writes `docs/benchmarks.md` and the mdBook copy. CI uploads
  `target/bench.json` as an artifact.
- KVM is attempted first. If the probe boot does not reach `BENCH: done`, the
  harness continues on TCG and records `kvm: false` instead of silently mixing
  accelerators.

## Consequences

- Three runs are enough to expose gross variance but not to claim tight
  confidence intervals. The JSON keeps every sample so a longer series can be
  analysed offline.
- Boot-to-init is dominated by kernel self-tests and by the allocator stress
  smoke test in normal builds; the full 10 000-iteration stress remains in the
  stress and soak gates.
- Comparing numbers is only valid within the same accelerator and QEMU major
  version. The generated header makes that explicit.

## Alternatives considered

- **A single run**: fast but hides variance and makes p99 meaningless.
- **Wall-clock-only boot timing**: misses the guest's view of scheduler and
  driver initialisation. Both clocks are reported.
- **External benchmark frameworks**: another dependency and a larger harness
  for a small set of deterministic measurements.
