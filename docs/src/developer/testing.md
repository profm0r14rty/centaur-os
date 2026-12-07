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

Ordinary `cargo xtask qtest` cases build the test ISO, boot it headless under
QEMU with `isa-debug-exit`, and check serial markers plus the QEMU exit code.
The `product-boot` and `product-persist` cases build the product ISO instead and
drive it through the serial console; they never expect a marker or a debug-exit
code.

## Product/test boundary

`cargo xtask check` includes `product-check`. It builds the kernel and product
userland in isolated `target/product-check` directories (debug and release),
rejects every artifact containing `QTEST:`, qtest/self-test symbols,
`isa_debug_exit`, `BOOTSTEP`, or `BENCH:`, and fails if `cargo tree -e features`
shows `selftest`, any `qtest-*`, `checkpoints`, or `lockdep`. The ADR is
[ADR-0046](../../adr/0046-product-test-image-split.md).

### Product qtests

`product-boot` waits for the fixed `centaur> ` prompt on serial, then injects
`uname`, `ls`, `hwinfo`, and `echo hi | wc` through the QEMU monitor and finally
`shutdown`. It requires ACPI power-off exit 0. `product-persist` builds a product
CentaurFS disk, writes `persist.txt`, shuts down, boots the same disk again,
reads the file, and shuts down again.

Both cases run on KVM and TCG by default; `--accel` restricts them to one. The
harness records the host-side time from QEMU spawn to the first prompt and
prints `time_to_prompt_ms`. The product binary contains no test marker, so the
assertions come only from the shell output and the QEMU exit status. The product
ISO is built by `cargo xtask iso`; an explicit `qtest --iso` is used as supplied.
See [ADR-0048](../../adr/0048-product-qtests.md).

### Splash screenshots

The `splash` and `splash-panic` cases open a QEMU monitor socket, force a
1024x768 VGA mode, wait for a kernel marker, issue `screendump`, and decode the
resulting binary PPM. `splash` builds the kernel with `qtest-splash`, boots with
the test-only `splash=hold` option, and waits for `QTEST: splash hold`; hold
mode paints the final milestone at full opacity, so the dump cannot land at a
different fade stage on a faster or slower run. The case checks that the mark
has bright pixels, that its bounding-box centre is within 2 px of the screen
centre, that the top and bottom background colours match the configured
gradient, and that the full screen is within tolerance of
`splash-1024x768.ppm`. It then triggers handoff and checks that the next dump
has no bright splash pixels in the mark area. On a golden mismatch the harness
saves `actual.ppm`, `golden.ppm`, an amplified `diff.png`, and `stats.json`
(bounding boxes, delta histogram, affected rows) in
`target/qtest-failures/splash-<timestamp>/` and prints the bounding box.
`splash-panic` keeps `splash=on` and checks that the panic dump has no mark and
a predominantly red backdrop. `splash-shell` exercises the real
`INFO_SPLASH_DONE` call from the interactive shell, while `splash-off` and
`splash-verbose` verify the text console policies.

### Hermetic network tests

No qtest case needs the internet. `net-stack` starts a small UDP DNS server in
`xtask`, bound to `127.0.0.1:5353`, with a fixed zone of `.test` names (RFC
6761). QEMU user networking maps the guest address `10.0.2.2` to host loopback,
so the test resolver is pointed at `10.0.2.2:5353` and answers from the fixed
zone. The DHCP-provided server on port 53 remains the production default;
`kernel::net::set_resolver` exists only as the test override. The harness also
asserts that the guest actually queried the local server, so a fallback to a
real resolver is a failure rather than a silent pass.

The `net-http` and `fetch` cases keep using host-side TCP servers on loopback
(`8090` for the fetch test server and `8080` forwarded to the guest `chttpd`).

Verify the hermetic property by removing the network namespace's connectivity:

```sh
unshare -rn -- sh -c 'ip link set lo up; cargo xtask qtest --case net-stack --accel tcg'
```

Only loopback exists in that namespace, so a test that touched the internet
would fail.

### Repeating a case (flake hunting)

```sh
cargo xtask qtest --case normal --repeat 50 --accel tcg --smp 1
cargo xtask qtest --case all    --repeat 5  --accel kvm --smp 4
```

`--repeat N` runs the selected case (or every default case for `all`) N times,
keeps going after a failure, prints a per-case pass table, and exits non-zero
if any iteration failed. For a single case the first iteration builds the ISO
and the rest reuse it (`target/qtest-repeat-<case>.iso`), so the host is not
busy compiling while the next guest boots; that host load was itself enough to
perturb the timer self-test. On a failure the harness saves, under
`target/qtest-failures/<case>-<timestamp>/`:

- `serial.log` (every matching serial log, including multi-boot cases),
- `hoofprint.txt` (the Hoofprint / flight-recorder lines from that log),
- `qemu-command.txt` (the exact QEMU invocation), and
- `failure.txt` (case, iteration, accelerator, CPU, SMP, and the error).

Every `qtest` invocation also writes `target/qtest-report.json` (machine
readable) and `target/qtest-report.xml` (JUnit, for CI). CI uploads both plus
any failure directories.

### Expected failures and the phase gate

`tests/expected-fail.txt` lists the only cases allowed to fail, with the phase
that will fix them:

```text
# case      phase  reason
r4-kill     F2     delayed kernel-stack reclamation ...
```

A listed case that fails is reported as expected and does not fail the run. A
listed case that **passes** fails the run, so the entry cannot rot. `cargo
xtask phase-gate` runs `check` and the full KVM `-smp 4` sweep, then writes
`target/phase-gate.json` (`case`, `accelerator`, `cpu`, `smp`, `result`,
`duration_ms`).

### Bisecting a regression

```sh
cargo xtask bisect-plan                       # print the commit range and commands
cargo xtask bisect-case cfs-full              # 0 pass, 1 fail, 125 cannot build
cargo xtask bisect-case net-http --smp 4
```

`bisect-case` forces KVM, builds the checkout, and runs exactly one case, so it
is suitable for `git bisect run`. Build the runner once at HEAD
(`cargo build -p xtask --release`) if an intermediate checkout predates the
subcommand, and invoke `target/release/xtask bisect-case` directly.

### Accelerator, CPU model, and SMP

`run` and `qtest` choose **KVM** when `/dev/kvm` is usable and fall back to
TCG otherwise, printing the decision before the boot. Force one explicitly and
pick a CPU model:

```sh
cargo xtask qtest --case normal --accel kvm --cpu host
cargo xtask qtest --case normal --accel tcg --cpu max
cargo xtask run  --accel tcg --cpu qemu64 --smp 4
```

Every qtest result line names the accelerator and CPU model, for example
`qtest case 'normal' passed: accelerator=KVM cpu=host ...`. The default CPU is
QEMU's `qemu64`; KVM runs that are meant to model real hardware should pass
`--cpu host`.

The cross-accelerator matrix runs the boot, exception, device, filesystem,
userland, and SMP cases on:

| Accelerator | CPU model | `-smp` |
| --- | --- | --- |
| TCG | `qemu64` | 1, 4 |
| TCG | `max` | 1, 4 |
| KVM | `host` | 1, 4 |

```sh
cargo xtask qtest --matrix
```

If `/dev/kvm` is not usable (for example in most CI containers) the KVM rows
are skipped with `kvm skipped: /dev/kvm is unavailable`; the TCG rows still
run. The matrix excludes the five-minute `soak`, the five-minute synchronous
`sysfuzz`, and the long `stress` case, which have dedicated single-case gates,
and treats the cross-CPU `smp-sched` case as vacuously skipped when `-smp 1` is
requested. Cases that need SMEP/SMAP (`negative`) keep `-cpu max` inside the
TCG `qemu64` row; all other cases use the row's CPU model.

The Phase R1 gate was run on the following host:

- Linux `7.3.5-arch1-1`, QEMU `11.1.3`
- Intel Core i3-1115G4 (11th Gen, AVX-512 capable, x2APIC, SMEP/SMAP/UMIP)
- KVM with `-cpu host` at `-smp 1, 2, 4, 8`

`-accel kvm,kernel-irqchip=off` does not work on this host: QEMU rejects it
with `KVM does not support userspace APIC`, before the guest starts. That is a
host/KVM limitation, not a kernel result, and is recorded here so the variant
is not mistaken for a passing boot.

```sh
cargo xtask qtest                    # every case
cargo xtask qtest --case normal
cargo xtask qtest --case trace
cargo xtask qtest --case crash
cargo xtask qtest --case sysfuzz
```

| Case | QEMU exit | What it proves |
| --- | --- | --- |
| `normal` | 33 | boot, memory, scheduler, processes, capabilities, IPC, userland |
| `panic` | 35 | panic diagnostics and backtrace |
| `double-fault` | 37 | IST `#DF` path |
| `ro-page` | 39 | write to a read-only page faults with error `0x3` |
| `stack-overflow` | 41 | guarded kernel stack overflows into the guard page |
| `lockdep` | 43 | lock-order inversion is detected |
| `input` | 45 | PS/2 keys arrive through the input capability |
| `virtio-blk` | 47 | virtio-blk read, write, and flush |
| `nvme` | 49 | NVMe read, write, and flush |
| `net-arp` | 51 | virtio-net and ARP resolve the QEMU gateway |
| `net-stack` | 53 | DHCP, ping, and DNS against the hermetic host resolver |
| `net-tcp` | 55 | 10 MiB in-kernel TCP loopback with checksums |
| `net-http` | 33 | guest `chttpd`, host-forwarded fetch, ping, and ifconfig |
| `kaslr` | 57 | the kernel base changes between two boots |
| `negative` | 59 | SMEP, SMAP, W^X, and ring-3 boundaries fault |
| `sysfuzz` | 33 | five minutes of random hostile syscalls |
| `shutdown` | 0 | ACPI power-off |
| `cfs` | 33 | CentaurFS persistence and snapshot rollback across two boots |
| `cfs-full` | 33 | async, utilities, and 8-thread fsstress on a CentaurFS root |
| `cfs-rollback` | 33 | boots the Limine rollback entry as the default entry |
| `cfs-shell` | 33 | interactive shell pipeline on a CentaurFS root |
| `cfs-net` | 33 | ifconfig, ping, and fetch on a CentaurFS root |
| `fsstress` | 33 | five-minute, 8-thread fsstress soak at `-smp 4` |
| `shell` | 33 | the shell and core utilities |
| `power-init` | 0 | PID 1 powers the machine off |
| `smp` | 33 | every requested CPU comes online |
| `smp-sched` | 33 | per-CPU queues, affinity, IPIs, and TLB shootdown |
| `stress` | 33 | thread/allocator/IPC stress |
| `soak` | 33 | five minutes of repeated stress rounds |
| `trace` | 33 | Hoofprint records and Chrome JSON schema |
| `crash` | 35 then 33 | panic record, reboot, and crashlog after restart |
| `bootprofile` | 63 | boot-time Hoofprint event profile |
| `cpu-max` | 33 | normal boot on `-cpu max` (SMEP/SMAP present) |
| `pat` | 65 | IA32_PAT programming and readback |
| `product-boot` | 0 | product shell, four commands, and ACPI power-off |
| `product-persist` | 0 | product file write, shutdown, reboot, and read back |

`cargo xtask crash-loop --iterations N` SIGKILLs QEMU while `fsstress` is
running, runs `cfsck --repair` on the same image, and then requires a second
`cfsck` pass to be clean. The image is reused across iterations.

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
excluded from full Miri because its IRQ wrappers use inline assembly; loom
covers that protocol instead. The per-crate test budget lives in
`crates/test-config.rs`, which is included with `#[path]` rather than a new
dependency: under `cfg(miri)` it cuts property cases, collection sizes, and
explicit loop counts.

`cargo xtask ci-miri-fast` covers the unsafe-bearing crates (`cap`, `ring`,
`lock`, `mm`, `sched`, `fs`, `abi`, `vfs`) in the push-CI budget.
`cargo xtask ci-miri-full` keeps the long budgets and runs weekly.

## Benchmarks

```sh
cargo xtask bench --runs 5 --update-docs
```

This boots a benchmark image, collects in-guest TSC measurements plus host boot
time, and writes `target/bench.json` and `target/bench.md`. With
`--update-docs` it also updates `docs/benchmarks.md`. Never compare numbers
from different accelerators (KVM versus TCG) or different host CPUs.

Benchmarks need KVM and a quiet host, so they are not a push-CI gate.
`cargo xtask ci-bench-schema` runs the generator against
`tests/fixtures/bench_input.txt` and compares the JSON and Markdown with
`bench_expected.json`/`bench_expected.md`.

## CI jobs

Every job starts with `cargo xtask ci-doctor --job <name>`, which writes
`target/doctor-<job>.txt`; that report is uploaded as an artifact. Push CI has:

| Job | Command | Notes |
| --- | --- | --- |
| check | `cargo xtask ci-check` | target 15 min |
| qtest-core | `cargo xtask ci-qtest-core` | curated TCG list, target 25 min |
| docs | `cargo xtask ci-docs` | internal links only |
| supply-chain | `cargo xtask ci-supply-chain` | `cargo deny --locked check` + audit |
| miri-fast | `cargo xtask ci-miri-fast` | unsafe-bearing crates, target 15 min |

The scheduled workflow runs `ci-qtest-full-tcg` nightly, and
`ci-miri-full`, `ci-fuzz-smoke --seconds 300`, and `ci-linkcheck-external`
weekly. `cargo xtask ci-container <job>` runs the same command in
`ci/Dockerfile`, which reproduces a hosted runner; it does not receive
`/dev/kvm`, so qtests take the TCG path.

## CI jobs

Every workflow build/test step is an `xtask` command, so the same command runs
locally and on GitHub:

| Command | CI job |
| --- | --- |
| `cargo xtask ci-check` | fmt, clippy, host tests, loom, unsafe audit, brand, kernel build, syscall docs |
| `cargo xtask ci-qtest` | the default boot-test suite (TCG on GitHub runners) |
| `cargo xtask ci-miri` | Miri over every host-testable crate |
| `cargo xtask ci-supply-chain` | `cargo deny check` and `cargo audit` |
| `cargo xtask ci-docs` | syscall reference, typos, mdBook, rustdoc, link check |
| `cargo xtask ci-fuzz-smoke --seconds 300` | weekly fuzzing, one budget for every target |
| `cargo xtask ci-bench` | benchmark trend data |
| `cargo xtask ci-release-dry-run X.Y.Z` | build and boot-test the release ISO, publish nothing |

- **CI** — `ci-check`, `ci-qtest`, `ci-miri`, `ci-supply-chain`, and
  `ci-bench` (benchmarks on `main` only), and uploads the qtest JSON/JUnit.
- **Docs** — `ci-docs`, then the Pages deployment.
- **Fuzz** — weekly `ci-fuzz-smoke` with a committed seed corpus.
- **Release** — on a `v*` tag: build, test, and publish. A manual run has a
  `dry_run` input (default true) that runs `ci-release-dry-run` instead.

## A practical loop

```sh
cargo xtask check
cargo xtask qtest --case normal
cargo xtask qtest --case shell
```

Run the narrowest case that covers the code you touched, then the full matrix
before reporting. A gate is only "passed" when you ran it and saw it pass.
