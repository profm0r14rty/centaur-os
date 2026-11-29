# Testing and the gates

CentaurOS has two levels of testing: fast host tests and real boot tests. Both
run in CI, and both are expected to pass before a change lands.

## Host tests

```sh
cargo test --workspace --exclude chiron
```

Every host-testable crate lives under `crates/` and is `no_std`. Tests cover
pure policy, parsers, wire formats, allocator invariants, page-table splits,
filesystem trees, and the network stack. Property tests use `proptest` with a
fixed case count in CI.

```sh
cargo xtask loom      # model-check the ticket-lock protocol
cargo xtask audit-unsafe
cargo xtask brand-check
cargo xtask linkcheck
cargo deny check
cargo audit
```

## Boot tests (`qtest`)

`cargo xtask qtest` builds the real ISO, boots it headless under QEMU with
`isa-debug-exit`, and checks both serial markers and the QEMU exit code.

```sh
cargo xtask qtest                    # every case
cargo xtask qtest --case normal
cargo xtask qtest --case trace
cargo xtask qtest --case crash
cargo xtask qtest --case sysfuzz
```

| Case | What it proves |
| --- | --- |
| `normal` | boot, memory, scheduler, processes, capabilities, IPC, userland |
| `panic` | panic diagnostics and backtrace |
| `double-fault` | IST `#DF` path |
| `ro-page` | write to a read-only page faults with error `0x3` |
| `stack-overflow` | guarded kernel stack overflows into the guard page |
| `lockdep` | lock-order inversion is detected |
| `input` | PS/2 keys arrive through the input capability |
| `virtio-blk`, `nvme` | block drivers read, write, and flush |
| `net-arp`, `net-stack`, `net-tcp`, `net-http` | the network stack |
| `kaslr` | the kernel base changes between boots |
| `negative` | SMEP, SMAP, W^X, and ring-3 boundaries fault |
| `sysfuzz` | five minutes of random hostile syscalls |
| `shutdown` | ACPI power-off |
| `cfs` | CentaurFS persistence and snapshot rollback across two boots |
| `shell` | the shell and core utilities |
| `power-init` | PID 1 powers the machine off |
| `smp`, `smp-sched` | AP bring-up and cross-CPU scheduling |
| `stress`, `soak` | allocator and scheduler stress |
| `trace` | Hoofprint records and Chrome JSON schema |
| `crash` | panic, reboot, read the crash record |
| `bootprofile` | boot-time Hoofprint event profile |

The negative cases are the important ones for a capability system: they prove
that a process cannot read kernel memory, write read-only data, execute a heap
page, or escape its address space, and that the failure is a signal rather than
a kernel panic.

## Fuzzing and Miri

```sh
cargo +nightly fuzz run elf_parse
cargo +nightly fuzz run manifest_parse
cargo +nightly fuzz run cfs_mount
cargo +nightly fuzz run net_parse
cargo +nightly fuzz run tcp_segment
cargo +nightly fuzz run shell_parse
cargo +nightly fuzz run ring_sqe

MIRIFLAGS=-Zmiri-disable-isolation cargo miri test -p centaur-fs
```

The weekly workflow runs each fuzz target for five minutes. `centaur-lock` is
excluded from Miri because its IRQ wrappers use inline assembly; loom covers
that protocol instead.

## Benchmarks

```sh
cargo xtask bench --runs 5 --update-docs
```

This boots a benchmark image, collects in-guest TSC measurements plus host boot
time, and writes `target/bench.json` and `target/bench.md`. With
`--update-docs` it also updates `docs/benchmarks.md`. Never compare numbers
from different accelerators (KVM versus TCG) or different host CPUs.

## CI jobs

- **CI** — the check gate, the full `qtest` matrix, Miri, `cargo deny`/`audit`,
  and benchmark artifacts on `main`.
- **Docs** — generated syscall reference, mdBook, link check, typos, rustdoc,
  and the Pages deployment.
- **Fuzz** — weekly fuzzing with a committed seed corpus.
- **Release** — on a `v*` tag: build the versioned ISO, test it, and publish it.

## A practical loop

```sh
cargo xtask check
cargo xtask qtest --case normal
cargo xtask qtest --case shell
```

Run the narrowest case that covers the code you touched, then the full matrix
before reporting. A gate is only "passed" when you ran it and saw it pass.
