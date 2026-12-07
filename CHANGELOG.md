# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased] - Phase R8

### Splash golden regression (Phase S1)

- Added the test-image-only `splash=hold` boot option. It paints the final
  milestone at full opacity, ignores earlier milestone animations, and prints
  `QTEST: splash hold`; the `splash` qtest screenshots only after that marker.
  This removes the boot-timing dependence from the golden comparison.
- Failed splash comparisons now save the actual frame, golden frame, an
  amplified diff PNG, and a JSON summary with both bounding boxes, the delta
  histogram, and affected rows instead of only the serial log.
- Known issue, not fixed in this phase: the production fade still blends each
  milestone over the previous partial mark, which can leave the final mark a
  few levels brighter than a single render when the CR3-switch repaint lands
  early. The hold test bypasses that animation; changing it needs its own
  micro-goal because it changes boot-time framebuffer work.

### CI without KVM (Phase C1)

- `xtask` discovers OVMF through QEMU firmware descriptors (Arch, Ubuntu 24.04,
  Fedora layouts; fixture-tested), with same-size filename fallbacks and
  `CENTAUR_OVMF_CODE`/`CENTAUR_OVMF_VARS` overrides. The old hard-coded
  `OVMF_VARS.fd` probe is gone (ADR-0053).
- `cargo xtask doctor` reports QEMU, accelerators, the chosen and rejected
  firmware candidates, xorriso, mtools, Limine, `/dev/kvm`, and free disk.
- Push CI is split into `check`, curated TCG `qtest-core`, `docs`,
  `supply-chain`, and `miri-fast`; the full TCG sweep, full Miri, external link
  checks, and fuzz smoke moved to the scheduled workflow. The KVM benchmark job
  was removed and replaced by `ci-bench-schema` fixtures.
- `crates/test-config.rs` cuts property and loop budgets under Miri;
  `ci-miri-fast` covers the unsafe-bearing crates, `ci-miri-full` stays weekly.
- `pin-project-lite` moved past the yanked 0.2.18; every workspace crate is
  `publish = false`, deny bans registry wildcards while allowing path
  dependencies, and Dependabot now groups cargo and action updates.
- `ci/Dockerfile` plus `cargo xtask ci-container <job>` reproduce a hosted
  runner without `/dev/kvm`.
- Fixed the Docs job: mdbook 0.5.4 matches mdbook-mermaid 0.17.1, a private
  intra-doc link in `centaur-vfs` and two kernel intra-doc links no longer trip
  `RUSTDOCFLAGS=-D warnings`, and `typos` no longer scans the binary splash PPM
  fixture.
- `centaur-mm::alloc_contiguous` now rounds the *run start* up to the requested
  alignment, not just the search cursor. Hosted-runner QEMU 8.2 exposed this in
  the frame-allocator self-test (frame 0 is not free there).

### Regression hunt and ABI hardening (Phase F1)

- `cargo xtask bisect-case <case> [--smp N]` builds the checkout and runs one
  case on KVM, returning 0/1/125 for `git bisect run`; `bisect-plan` prints the
  R3-to-HEAD command sequence.
- Fixed a user-thread entry that returned by popping `argc` (zero) and faulting
  at address zero (`fsstress`, PID 12). `thread_create` now takes a return
  trampoline (`ABI 17`), and `thread-ret` is a dedicated qtest.
- Fixed sockets: a freshly created socket is closed/unbound instead of
  `LISTEN`, so `connect` no longer fails with `EINVAL`; `net-http` and
  `cfs-net` pass again.
- Host test servers bind an ephemeral port with a drop guard, eliminating the
  `Address already in use` failure left by a failed case.
- Multiprocessor boots stay in xAPIC mode; enabling x2APIC first made Limine's
  AP release fault. `cpu-max` still covers x2APIC on one CPU (ADR-0050).
- Capability, net-scope, spawn-allowlist, and filesystem permission denials
  return `ECAPDENIED` (1000), never `EINVAL`; tools print
  `permission denied by policy: <rule>` (ADR-0052).
- `centaurlib` checks the kernel ABI version at startup and exits 126 with a
  clear message on mismatch; `check` verifies a shared `centaur-abi-v<N>` tag in
  both ELFs.
- `qtest --case all` honours a tracked `tests/expected-fail.txt`; a listed case
  that passes fails the run. `cargo xtask phase-gate` runs `check` plus the KVM
  `-smp 4` sweep and writes `target/phase-gate.json`.

### Product/test image split (Phase P0.1)

- Product builds now enable no test feature. `selftest` compiles the kernel
  self-tests, stress runs, and `QTEST:` markers; `qtest` implies `selftest` and
  compiles `isa-debug-exit` writes and test fault helpers; `checkpoints`
  enables the COM1 boot checkpoints. Every `qtest-*` case implies `qtest`.
- `kernel/src/main.rs` gates every self-test call and marker behind
  `selftest`; a product panic prints the banner and halts without touching the
  QEMU debug-exit port.
- PID 1 is split into a product path and the legacy `selftest` driver. The
  product utility library also has a `selftest` feature, and test-only
  utilities declare `required-features = ["selftest"]`.
- `cargo xtask iso` builds the product image, `iso --test` builds the
  development/test image, and `iso --features` implies `--test`. `qtest` always
  builds a test image; `release` and `run` build product images.
- New `cargo xtask product-check`, also part of `check`: it builds debug and
  release product artifacts in isolated target directories, rejects `QTEST:`,
  qtest/self-test symbols, `isa_debug_exit`, `BOOTSTEP`, and `BENCH:`, and fails
  if the feature graph enables `selftest`, `qtest-*`, `checkpoints`, or
  `lockdep`.
- ADR-0046 records the compile-time profile boundary.

### Product init, boot configuration, and welcome banner (Phase P0.2)

- New `centaur-bootcfg` host-tested `no_std` crate parses `/etc/boot.toml`:
  `[console]`, `[shell]`, and repeated `[[service]]` tables. A missing or
  malformed file falls back to defaults with a diagnostic.
- Product PID 1 applies the console targets through the new
  `INFO_CONSOLE_SET` query (ABI 16, PID 1 only), starts `/bin/logd`, starts
  configured services, then runs the shell. The shell is restarted when it
  exits.
- The shell welcome banner prints the kernel version, the xtask-injected
  `git-short-hash date` build id, and `type help for a list of commands` after
  the splash hands off.
- `help` now lists builtins and `/bin` utilities, and `help NAME` explains one
  command. The prompt is the contiguous `centaur> ` string.
- `shutdown` and `reboot` are shell builtins. They signal PID-1 monitor threads
  so the kernel's PID-1-only power syscalls remain enforced.
- `/etc/boot.toml` ships in the product initramfs; the test image keeps its
  existing `/etc/services` and `/etc/interactive` path.
- New ADR-0047 documents the boot configuration and PID-1 power broker.

### Product qtests (Phase P0.3)

- New `product-boot` qtest: builds the product ISO, waits for the fixed
  `centaur> ` prompt on serial, injects `uname`, `ls`, `hwinfo`, and
  `echo hi | wc` through the QEMU monitor, then issues `shutdown` and requires
  ACPI power-off exit 0. Runs on KVM and TCG by default.
- New `product-persist` qtest: builds a product CentaurFS disk with
  `mkdisk --product`, writes `persist.txt`, shuts down, boots the same disk
  again, reads the file back, and shuts down again.
- The product harness records the host-side time from QEMU spawn to the first
  prompt and prints `time_to_prompt_ms`. Product images still contain no test
  markers, hooks, or debug-exit writes; assertions use shell output and QEMU
  exit status only.
- `mkdisk --product` writes product PID 1, the product utility set, and
  `/etc/boot.toml`, with no test-only programs.
- New ADR-0048 records the product-qtest harness and its timing semantics.

### Human-facing product boot (Phase P0.4)

- `cargo xtask run` now boots the product image by default with a GTK window
  (SDL fallback), serial on stdio, KVM when usable (printed), 4 vCPUs, 1 GiB,
  user-mode networking with `8080->80` and `2222->2222`, and a persistent
  `target/centaur-root.img` created with product `mkdisk` on first use.
- New `--disk PATH`, `--no-disk`, `--test-image`, and `--help` flags. The test
  image keeps its old no-disk default; `--disk` creates a full test disk.
- `--display` probing selects GTK then SDL and tells the user to use
  `--headless` when neither exists. The QEMU window keeps the standard
  `Ctrl-Alt-G`/`Ctrl-Alt-2` keyboard capture.
- New Booting CentaurOS chapter with the exact UEFI and BIOS QEMU command
  lines, networking, disk reset, keyboard capture, and troubleshooting.
- New ADR-0049 records the run defaults.

### Boot splash (Phase B2)

- New `centaur-gfx` `no_std` crate: mask-validated `PixelFormat`, rectangle,
  vertical and radial gradient fills, alpha blending, 2x2 box downscale,
  integer mask upscale, and a rounded progress bar. Golden PPM fixtures cover
  the real 320 and 192 brand marks; property tests cover arbitrary sizes and
  offsets. The crate forbids unsafe code and every operation clips.
- `kernel/src/splash.rs` paints the mark on a `#0E3248` to `#05141E` gradient
  with a `#FFFFFF` to `#C8D3DC` mark gradient, using the 320 asset at 720p,
  the 192 asset at 480p, and a 2x upscale of the 320 asset at 2160p. It fades
  in from TSC reads at five milestones and hands off when PID 1 reaches the
  shell via `INFO_SPLASH_DONE`.
- `splash=on|off|verbose` (auto: on with a framebuffer, off in qtest) and
  `quiet` are documented; the text console is used immediately for `off`,
  `verbose`, missing framebuffers, and every panic. Panics clear the splash and
  paint a dark red backdrop before the red banner.
- The framebuffer text sink is suppressed while the splash is active. Logger
  records still go to serial and to a new bounded kernel ring; the `logcat`
  utility prints it through `INFO_LOG_RING`.
- New `splash_start` and `splash_end` Hoofprint events. The measured render
  cost under KVM at 1024x768 is about 2 ms.
- New qtest cases: `splash` and `splash-panic` capture QEMU screen dumps through
  the monitor and verify logo pixels, 2 px centring, background colour, and a
  golden diff at 1024x768; `splash-off`, `splash-verbose`, and `logcat` cover
  the command-line and ring paths.

### Diagnostics and boot options (MG R8.5)

- New `hwinfo` utility and `INFO_HWINFO` (ABI 15) query. The kernel renders
  CPU identity/features, TSC, APIC mode, memory statistics, the ACPI snapshot,
  every PCI function with its bound driver, block devices, USB counts, and
  input counters. The same renderer runs at boot and prints
  `QTEST: hwinfo ok bytes=...`.
- `kernel/src/bootopts.rs` parses and applies `console=`, `quiet`, `debug`,
  `nomsi`, `noapic`, `nox2apic`, `mitigations=` (reserved), and `fb-log`.
  `root=` and `snapshot=` remain with the file-system layer.
- The console has selectable serial/framebuffer sinks. `fb-log` renders at 2x
  with a forced white-on-black palette so a phone photo stays readable.
- `nox2apic` now works: the kernel no longer asks Limine for `MP_FLAG_X2APIC`
  (Limine enabled x2APIC before the kernel ran, and KVM faults when bit 10 is
  cleared afterwards). SMP still passes with the kernel programming both modes.
- New qtest cases: `hwinfo` (runs `/bin/hwinfo` in the shell), `bootopts`,
  `quiet`, `nox2apic`, `nomsi` (AHCI polling), and `console-fb`.

### xHCI and USB HID (MG R8.4)

- New `centaur-usb` crate: 16-byte TRB encoding (setup/data/status/normal/
  link/commands), event decoding, `PORTSC` decoding, device/config descriptor
  walking to a HID boot interface, boot keyboard/mouse report decoding, and a
  HID usage-to-key map. 12 host tests.
- `kernel/src/xhci.rs`: controller reset, DCBAA, command/event rings, root-port
  reset and enumeration, slots, synchronous control transfers, `SET_CONFIGURATION`,
  HID boot protocol, interrupt IN endpoints, one level of hub enumeration, and
  report injection into the shared input queue. Completions are polled from the
  timer tick; no MSI is used.
- `kernel/src/input.rs`: `inject_event` feeds USB reports through the same
  modifier/repeat/queue path as the PS/2 decoder.
- New qtest cases: `usb-input` (keyboard + mouse on `qemu-xhci`, keys and
  `mouse_move` injected with the 8042 disabled) and `usb-hub` (keyboard behind
  one hub port).

### AHCI / SATA storage (MG R8.3)

- New `centaur-ahci` crate: host-testable host/port register offsets and field
  decoding, the 32-byte command header, the 20-byte H2D FIS, PRDT entries
  (`bytes - 1` encoding, interrupt bit on the last entry), and IDENTIFY parsing
  (model words, LBA28/48 capacity, 4 KiB logical sectors).
- `kernel/src/ahci.rs` resets the HBA, enumerates ports, waits for the first
  D2H FIS before trusting `PxSIG`, skips ATAPI, issues IDENTIFY, and implements
  `BlockDevice` with `READ DMA EXT`/`WRITE DMA EXT`/`FLUSH CACHE EXT` using a
  32 KiB bounce buffer and up to eight PRDT entries. MSI wakes the completion
  poll; polling is the fallback.
- Block registry: `root=ahci` (alias `sata`), and a `cfs-ahci` boot mounts a
  CentaurFS image from the AHCI disk.
- New qtest cases: `ahci` (explicit `-device ich9-ahci`, IDENTIFY, multi-entry
  PRDT, 1000 random sectors), `ahci-poll` (same workload with MSI compiled out),
  and `cfs-ahci` (`root=ahci`).

### ACPI and timer robustness (MG R8.2)

- The FADT parser now exposes the DSDT address (`X_DSDT` preferred). A minimal
  AML shape scanner, `centaur_acpi::find_s5`, extracts the `_S5` package's two
  sleep types without building a namespace or executing anything. `power`
  uses the scanned values first and falls back to 5 then 0. QEMU's q35 DSDT
  scans as `(0, 0)`.
- The MADT may describe several I/O APICs. `centaur_acpi::IoApicSet` sorts them
  by GSI base and routes a GSI to `(owner, pin)`; every I/O APIC is mapped and
  fully masked before the ISA IRQs are programmed. An x2APIC id above 254
  cannot be encoded in an RTE and leaves entries masked with a warning.
- x2APIC IPIs carry the full 32-bit destination in `ICR[63:32]`; the xAPIC path
  now rejects ids that do not fit instead of truncating them.
- An invariant TSC (`CPUID.0x80000007:EDX[8]`) makes the kernel trust a
  CPUID-derived frequency instead of requiring it to agree with calibration.
  Non-invariant CPUs keep the factor-of-four cross-check.
- `CPUID.1:ECX[24]` enables TSC-deadline mode on the boot CPU: the LVT is set
  to TSC-deadline and `IA32_TSC_DEADLINE` is re-armed every tick. Without it
  the LAPIC periodic mode is used.
- The HPET period is validated (1..=100,000,000 fs); an implausible value
  falls back to the PIT. `-machine q35,hpet=off` boots through the PIT path.
- New qtest fallback cases: `xapic` (`-cpu qemu64,-x2apic`), `invtsc`
  (`max,invtsc=on`), `no-invtsc` (`max,-invtsc`), `no-tsc-deadline`
  (`max,-tsc-deadline`), and `hpet-off` (q35 with no HPET).

### Guarded per-device MMIO mappings (MG R8.1)

- `mmio::ioremap(physical, length, cache_type)` replaces the fixed uncached
  device window and the bump-allocation `map_region`. Every device is mapped
  separately with one unmapped guard page before and after its pages; the local
  APIC, each I/O APIC, the HPET, each ECAM bus, each virtio capability, each
  NVMe register window, and each MSI-X table now have their own `IoMapping`.
- The `centaur-mmio` crate provides the allocation-free first-fit virtual
  allocator with 64 free-range slots and coalescing, so platform devices can be
  mapped before the kernel heap exists. It is host-tested with unit and
  `proptest` sequences.
- `IoMapping` owns its range and unmaps on drop. Device teardown uses the new
  `paging::unmap_device_pages`, which flushes the TLB without returning the
  firmware-owned physical pages to the RAM frame allocator.
- The boot self-test maps a RAM frame uncached, checks both guard pages are
  absent and the bytes round-trip, drops the mapping, and checks the virtual
  range is reused (`QTEST: ioremap ok`).
- 64-bit BARs above 4 GiB are exercised by the existing NVMe qtest case, whose
  BAR0 is at `0x8_0000_0000`.

## [Unreleased] - Phase R7

### Honest ring benchmarks

- `cargo xtask bench` now reports ring NOPs at batches 1, 32, and 128, the same
  workload with a submission-queue poll thread, and 4 KiB page-cache reads
  through `read` and through the ring.
- Admission batches completion posting: one stash lock and one wakeup per run of
  inline completions instead of one per entry, completions are written straight
  into the queue while it has room, and the SQE copy buffer is reused across
  submissions. Batch-32 NOPs fell from about 490 cycles/op to 37-47 ns/op.
- The documentation now states where the ring does not win: batch 1 (4.4x a
  syscall), a single 4 KiB page-cache read (11.1 us against 6.8 us), SQ-poll on a
  single vCPU (6.1 us/op), and inline-only workloads. The 10 000-connection echo
  comparison is recorded as not measured, with the socket and thread limits that
  block it.

### Event-driven async runtime

- The executor owns a timer queue: `Runtime::sleep` arms a deadline and the
  executor blocks until the earliest deadline or a completion, whichever comes
  first. A sleep submits no ring operation and costs one `nanosleep` for the
  whole wait.
- `Reactor::wait` takes a deadline, and the ring reactor implements it with
  `ring_wait`, so an executor with work in flight blocks on the completion queue
  instead of polling every millisecond.
- Futures are cancellation safe: dropping an `OpFuture` before it completes asks
  the reactor to cancel the operation, which releases its buffer and its pending
  slot instead of leaving them to a completion nobody reads.
- `Runtime` gains async socket futures (`socket_connect`, `socket_accept`,
  `socket_send`, `socket_recv`), so file, socket, and channel I/O travel the same
  non-blocking path.
- `wait_many` is event driven: it registers the calling thread on every selected
  object, re-checks readiness, and blocks once with the deadline. The 1 ms poll
  loop is gone.
- `centaur-async` gains `TimerQueue` with ordering, coalescing, boundary, and
  accounting tests, plus executor tests for timer order and cancel-on-drop.

### Truly asynchronous rings (ABI 14)

- `ring_enter` now admits instead of executing: each SQE is copied once,
  validated, resolved, and (for data operations) pinned, then either completes
  inline or becomes a kernel-owned pending operation. A blocking operation no
  longer stalls the producer or the rest of the batch.
- Pending operations are completed by the context that resolves them: the
  submitting thread, a worker thread (page-cache miss, block I/O, socket retry),
  the network service thread, or a timer expiry. Completed operations go through
  one bounded per-ring stash, so the completion queue keeps a single writer and
  `cq_overflow` still counts every loss.
- New `ring_wait` (69) blocks on the completion queue tail with a deadline. No
  polling. `ring_enter`'s `min_complete` now means "wait after admitting".
- Linked SQEs (`SQE_F_LINK`) with `LINK_TIMEOUT`, and a `CANCEL` opcode that
  matches pending operations by `user_data`. A cancelled operation reports
  `-ECANCELED`; one completion per operation is guaranteed by an atomic state
  machine under any race.
- Optional submission-queue poll thread per ring, gated by a `KIND_RINGPOLL`
  manifest grant, with an idle timeout. While it runs it is the only consumer of
  the submission queue.
- Fixed files (`ring_register` kind 1) and buffer release (`kind 2`/3). Pins are
  reference counted, and `mprotect` now rejects a pinned range because workers
  copy through the direct map.
- `centaur-ring` gains the pending-operation state machine, the completion stash,
  and linked-chain bookkeeping, each with host and property tests. Loom now also
  checks the cancel-versus-complete race and a two-producer stash.
- A process exit cancels every pending operation before its address space is torn
  down; a ring dropped with operations in flight completes them and frees its
  queue when the last one finishes.
- `exit_status_of` now looks a pid up before selecting a zombie, so a second
  child's status is reported even when an earlier zombie is still registered.

## [Unreleased] - Phase R6

### Pipes and structured streams

- New `pipe_create` syscall (68, ABI 13) returns read and write capability
  ends over a 64 KiB kernel ring. `read`/`write` accept pipe handles; the fourth
  argument is reserved as `flags`. A zombie closes its pipe ends at last-thread
  exit, so a blocked reader observes EOF without waiting for `wait`.
- New `centaur-pipe` (host-tested ring), `centaur-value` (shared `Value` and
  `Table`, with the ragged/non-ASCII rendering panics fixed), and
  `centaur-wire` (`no_std`, `forbid(unsafe_code)`: mode byte, length-prefixed
  frames for all eleven value kinds, node/depth/size budgets, fuzzed).
- `centaurlib` gains `stdin()`, `stdout()`, `stderr()`, `emit(value)`,
  `read_values()`, handle-bound `StreamReader`/`StreamWriter`, and
  `proc::spawn_with_stdio`. Spawn advertises pipe ends as `CENTAUR_STDIN`,
  `CENTAUR_STDOUT`, and `CENTAUR_STDERR`.
- The shell captures external stdout through a pipe and decodes structured
  output directly; text-only children keep the TSV fallback. stderr is a
  separate raw sink so a panic cannot corrupt a structured stream.
- New ADR-0038, IPC/userland/syscall docs, and the KVM qtest `r6-pipe`
  (structured, raw, stdin/EOF, `EPIPE`, 128 KiB backpressure, stderr).

## [Unreleased] - Phase R5

### Capabilities and policy

- Directory capabilities are real subtree roots: one canonicalisation pass
  rejects `..` above the capability, repeated slashes, and over-long paths;
  `open_at` derives descendants whose rights never exceed the parent. Mounts
  are crossed only below the capability.
- New `rename` (64) and `link` (65) syscalls; both require `WRITE` on both
  directory capabilities, so a subtree cannot move or link an entry out of
  itself. `mv` uses the atomic syscall with a copy+unlink fallback.
- Manifest v2 adds dotted grants (`fs.read`, `fs.write`, `net.remote`,
  `net.listen`, `spawn.programs`, `trace`) with per-grant optional lists.
  Policy v2 intersects CIDR:port rules, listen ports, and program allowlists.
- `Net` capabilities carry a remote/listen scope; `Spawn` capabilities carry a
  program allowlist and are required for every non-PID-1 `proc_spawn`.
- `cap_revoke` (66) invalidates a delegation tree, including copies moved over
  channels and inherited by child processes. Host proptests cover the revoked
  subtree, unrelated capabilities, rights shrinkage, and stale handles.
- New ADR-0035/0036/0037, a capability cookbook chapter, updated threat model
  and SECURITY notes, host tests, and the KVM qtest `r5`.

## [Unreleased] - Phase R3

### CentaurFS v2 under load

- The writer is now an incremental copy-on-write B+tree: a mutation copies the
  root-to-leaf path, splits on overflow, merges/rebalances on underflow, and a
  commit writes only dirty nodes. A one-key commit after 100k files writes 10
  blocks instead of rebuilding every leaf.
- Transaction groups (`begin`/`commit`/`fsync`) batch many operations into one
  commit. `fsync` on an empty group is exactly one device flush.
- Free space is tracked by extent records with birth and death generations.
  A block is reused only when no snapshot, registered reader, or crash-fallback
  superblock can reach it. Normal allocation no longer runs mark-and-sweep.
- On-disk format version 2: node headers and data extents carry a birth
  generation; free-tree values carry birth/death/state. Version 1 images are
  refused with `Unsupported` and require an offline migration.
- cfsck now proves reachability, reports leaked and orphan extents, and can
  rebuild the free map with `--repair` after a crash.
- New host tools: `cfs-bench` (1k/10k/100k one-commit table) and
  `cfs-space-cycle` (10k snapshot cycles plus a cfsck image).
- Kernel CentaurFS now uses per-inode sleeping locks, a four-shard page cache
  that never holds a spinlock across block I/O, throttled writeback, and
  sequential readahead. Shutdown and snapshot paths flush the cache.
- New userland `fsstress` (8 threads) and qtest cases `cfs-full`,
  `cfs-rollback` (Limine rollback entry is the default), and the five-minute
  `fsstress` soak. `xtask crash-loop` SIGKILLs QEMU under fsstress, repairs the
  image, and requires cfsck to be clean.

## [Unreleased] - Phases 13–14

Hoofprint tracing, the panic flight recorder, benchmarks, and the
documentation/branding/release work.

### Boot under KVM and real CPUs (Phase R1)

- `cargo xtask run` and `qtest` now take `--accel {kvm,tcg}` and
  `--cpu MODEL`; they default to KVM when `/dev/kvm` is usable and always print
  the accelerator and CPU model, including on every qtest result line.
- `cargo xtask qtest --matrix` runs `{tcg:qemu64, tcg:max, kvm:host}` at
  `-smp 1,4` and prints `kvm skipped` when KVM is unavailable. The complete
  KVM gate also passes `normal` at `-smp 1,2,4,8`.
- Allocation-free COM1 `BOOTSTEP` checkpoints and an early IDT make any
  pre-GDT exception print its vector, error code, RIP, and CR2 instead of
  triple-faulting silently.
- Fixed a real-accessibility bug that KVM exposed: `IA32_PAT` was programmed
  with a reserved memory type (`0x02` in entry 2), which raises `#GP` on real
  CPUs and under KVM. The value is now the architectural
  `WB/WT/UC-/UC/WC/UC/UC/UC` encoding. New `qtest --case pat` regression.
- Fixed the input capability race: it is now inserted before PID 1 is
  runnable, so a fast CPU cannot change the handle slot/generation before
  userland scans for it.
- Fixed the stack-canary reseed: `stackprot::reseed` is a naked function so
  changing `__stack_chk_guard` cannot invalidate its own saved canary.
- The futex ordering test now waits for the actual queue depth instead of a
  fixed sleep, removing an accelerator-dependent flake.
- The host-forwarded `net-http` gate waits for the guest interface, keeps PID 1
  alive briefly, and retries the forwarded connection, removing a KVM timing
  race. The matrix excludes only the long `sysfuzz`/`stress`/`soak` cases,
  which have dedicated gates.
- `cargo xtask bench` accepts `--accel`/`--cpu` and fails loudly instead of
  silently falling back to TCG when KVM was requested but the probe failed.

### Deterministic tests and CI (Phase R2)

- The `net-stack` qtest is hermetic: `xtask` runs a UDP DNS server on
  `127.0.0.1:5353` with a fixed RFC 6761 `.test` zone, and the guest resolver
  is pointed at `10.0.2.2:5353` through a test-only override. The DHCP server
  on port 53 stays the production default, and the gate passes inside
  `unshare -rn` with no external network.
- `cargo xtask qtest --repeat N` runs a case (or every case) N times, prints a
  per-case pass table, and records the run in `target/qtest-report.json` and
  JUnit XML. A single case is built once and the image reused for the remaining
  iterations. Failures archive the serial log, Hoofprint lines, and the exact
  QEMU command line under `target/qtest-failures/`.
- Flake fixes from the repeat runs: TLB shootdowns now retransmit a maskable
  IPI instead of waiting on a single possibly-lost NMI; the fairness workers
  wait for a common start barrier so the measurement window is identical for
  all of them; and the timer self-test samples 500 ms instead of 100 ms to
  average out host vCPU preemption without changing its 50% pass ratio.
- Every workflow build/test step is now an `xtask` command: `ci-check`,
  `ci-qtest`, `ci-miri`, `ci-supply-chain`, `ci-docs`, `ci-fuzz-smoke`,
  `ci-bench`, and `ci-release-dry-run`.
- Workflows pin third-party actions by commit SHA, use least-privilege
  permissions and concurrency cancellation, and cache cargo and Limine.
  `release.yml` gains a manual `dry_run` input that builds and boots the ISO
  without publishing.

### Documentation and release (Phase 14)

- A complete mdBook: quickstart, architecture overview, a boot walkthrough
  that links to source lines, one chapter per subsystem, a developer guide,
  an ADR index, a FAQ, a glossary, and mermaid diagrams.
- `cargo xtask gen-syscall-docs` generates the syscall reference from
  `centaur-abi`; `cargo xtask docs` builds the book and publishes rustdoc
  under `/api`.
- `deny(missing_docs)` on the kernel and every library crate; rustdoc builds
  with `RUSTDOCFLAGS=-D warnings`.
- Docs CI runs the generated-reference check, `typos`, the mdBook build, the
  local link checker, and deploys Pages on `main`.
- The CentaurOS brand kit under `assets/brand/`: theme-aware light/dark
  marks, the icon and favicon sets, a 1280x640 social preview, and raw
  boot-logo alpha masks. The README hero is a centered `<picture>` that
  follows the reader's colour scheme, and the docs site uses the mark,
  icon links, and a brand page.
- `cargo xtask brand-check` validates every brand file and rejects references
  to the retired logo, social preview, poster, and demo asset paths.
- The README now has a hero, a feature table, honest benchmark links, a
  repository map, and acknowledgements.
- `cargo xtask release X.Y.Z` builds a reproducible versioned hybrid ISO,
  `SHA256SUMS`, and release notes from this file.
- A tag-driven release workflow boots the artifact before publishing it.
- `docs/INSTALL.md` covers QEMU, VirtualBox, VMware, real hardware, and `dd`.

### Added

- `centaur-trace`: 32-byte events, per-CPU lock-free overwrite rings, a
  `.hoofprint` name section, and a Chrome trace-event encoder with a host-side
  JSON-schema test.
- `trace!` instrumentation for context switches, syscall enter/exit, IRQs,
  page faults, slab alloc/free, ring submit/complete, network RX/TX, and disk
  I/O. The disabled path is measured at roughly one load and one branch.
- `trace_acquire`, `trace_ctl`, and `crash_read` syscalls gated by the new
  `RIGHTS::TRACE`, plus the `trace` and `crashlog` tools (`on`, `off`, `dump`,
  `top`, `dump --chrome`).
- Panic-time flight-recorder dump and a 16 KiB crash record written directly
  to a device tail outside CentaurFS, surviving a reboot.
- `cargo xtask bench`: boot-to-init, null syscall, context switch, ring NOP,
  VMO touch, demand-zero page fault, CFS sequential/random I/O on virtio-blk
  and NVMe, and in-kernel TCP loopback throughput, with JSON and markdown
  output, median/p99, and a methodology page.
- `qtest` cases `trace`, `crash` (panic, reboot, read the record), and
  `bootprofile`, plus a CI benchmark-artifact job.

### Changed

- ABI version 11 appends the tracing and crash syscalls.
- CentaurFS can mount a filesystem whose block count is smaller than the
  device, which is how the crash tail is reserved.
- The full allocator stress runs only in the stress/soak gates; ordinary boots
  run 1 000 iterations, cutting `boot_to_init_ns` from ~10.75 s to ~1.74 s on
  the reference TCG setup.

## [0.3.0] - 2026-11-28

Phase 12: security hardening and verification.

### Added

- KASLR: the kernel is a static PIE (`ET_DYN` with `PT_DYNAMIC`); Limine
  applies a random 4 KiB-aligned slide and relocates the image. The base is
  printed only by debug/test builds, and `xtask qtest --case kaslr` proves it
  changes across boots.
- Stack protection: `-Z stack-protector=strong`, a per-boot `__stack_chk_guard`
  seeded from the TSC and reseeded from the CSPRNG, and a `__stack_chk_fail`
  panic.
- Zero-on-free frames under the allocator lock, `MAX_USER_COPY` and range
  validation in usercopy, tail clearing on a partial `copy_from_user`, and a
  constant-time comparison crate (`centaur-sec`) used for handle generations.
- `qtest-negative` (SMEP, SMAP, read-only data, heap NX, ring-3 kernel access,
  ring-3 stack guard) and a page-fault path that kills a faulting user process
  with SIGSEGV instead of panicking.
- `cargo xtask audit-unsafe`, which writes `docs/security/unsafe-inventory.md`
  and fails the gate when an `unsafe` block or impl lacks a `SAFETY` comment.
- cargo-fuzz targets for the ELF loader, manifest parser, CentaurFS mount,
  network parsers, TCP segment parser, shell parser, and ring SQE validator,
  with committed seed corpora and a weekly five-minute workflow.
- Miri over every host-testable crate in CI (except `centaur-lock`, whose IRQ
  wrappers use inline assembly and are covered by loom).
- `sysfuzz`: a ring-3 tool that issues random syscalls with hostile arguments
  for five minutes and prints a reproducible seed; `qtest --case sysfuzz`.
- `docs/security/threat-model.md`, `docs/security/hardening.md`,
  `docs/security/fuzzing.md`, and ADR-0027 on speculative execution.
- `cargo deny` and `cargo audit` CI jobs, a `deny.toml`, and a real disclosure
  process in `SECURITY.md`.

### Fixed

- Manifest path prefixes now reject `..` components, so `/etc/../secret`
  cannot satisfy an `/etc` grant.
- The negative-test user-fault path no longer reaps a process from an
  arbitrary context (which could deadlock); it reads the zombie status and
  leaves reaping to the parent.
- `xtask` reads qtest logs lossily so fuzzed debug output cannot hide markers.

## [0.2.0] - 2026-11-28

Phase 11: networking.

### Added

- `crates/centaur-net`: host-testable Ethernet, ARP (bounded expiring cache),
  IPv4, ICMP echo, UDP with a port table, a DHCP client, a DNS stub resolver,
  and an RFC 9293 TCP implementation (NewReno, RFC 6298 RTO, OOO reassembly,
  delayed ACK, Nagle, TIME-WAIT) with a seeded loss/duplication/reordering
  simulator.
- The `virtio-net` modern virtio-pci driver with interrupt-driven receive.
- Kernel networking: DHCP at boot, ARP/ICMP/UDP dispatch, DNS, a TCP service
  thread, and a `Net` capability that creates socket capabilities.
- ABI v10: `net_acquire`, socket create/connect/bind/listen/accept/send/recv/
  close, `net_info`, `net_ping`, `net_resolve`, and socket rights.
- Ring operations `SOCKET_CONNECT`, `SOCKET_ACCEPT`, `SOCKET_SEND`, and
  `SOCKET_RECV` with the same rights checks as the syscalls.
- Userland: `ifconfig`, `ping`, `fetch` (HTTP/1.1), `ncat`, and `chttpd`
  (live system information), plus `centaurlib::net` blocking/async APIs.
- Docs: networking chapter, ADR 0025 (own TCP versus smoltcp), ADR 0026
  (sockets as capabilities), and the MG 11.3 TCP design.

## [0.1.0] - 2026-11-28

The first userland release: Phase 9.

### Added

- `centaur-alloc`: a size-class heap over page-backed slabs with a `PageSource`
  boundary, large-allocation runs, host unit tests, and a payload-integrity
  proptest. Userland backs it with `vmo_create` + `vmo_map`.
- `centaur-async`: a poll-based executor (`block_on`, `spawn`) with waker
  scheduling, `sleep`, async read/write, channel send/receive, and a mock-ring
  test suite proving concurrent timer ordering and wakeup accounting.
- `centaurlib` v1: `_start` with argv/envp, a global heap, `Error`/`Result`,
  `File`/`Dir` over capabilities, a thread API, a safe ring client, output
  routing through a log channel, and the ring-backed runtime.
- `centaur-manifest`: a `forbid(unsafe_code)` TOML-subset parser for
  application manifests and `/etc/policy.toml`, with component-aware path
  attenuation, refusal/reduction decisions, unit/property tests, and a
  libFuzzer target.
- PID 1 is a service manager: it applies policy to manifests, starts the log
  service, runs a self-checking utility script, restarts crashing services with
  exponential backoff, and performs an orderly `sync` + power-off.
- `centaur-shell-core`: lexer, parser, typed evaluator, builtins, table
  rendering, and a pure line editor with history, kill ring, and completion.
- The `shell` binary: capability-backed host, external-program capture through
  private log channels, structured-output parsing, and injected-key support.
- Core utilities: `ls`, `cat`, `echo`, `mkdir`, `rm`, `cp`, `mv`, `stat`, `ps`,
  `free`, `uptime`, `uname`, `date`, `clear`, `hexdump`, `snapshot`,
  `shutdown`, `reboot`, `ed`, `centaurfetch`, plus `logd`, `captest`, and
  `crasher`.
- ABI v9: `sync`, `shutdown`, `reboot`, `info`, `mkdir`, `unlink`, record-based
  `proc_spawn` with argv/envp and an output process handle, and object-kind
  constants.
- User guide, application tutorial, manifest reference, five ADRs, and new
  `qtest` cases for the shell and orderly shutdown.

### Fixed

- The initial user stack now places argument and environment strings above the
  control block. The previous layout let the callee's downward-growing frame
  overwrite them, which made spawned programs see empty argv/envp.
- Main `-` and `/` PS/2 set-2 scancodes were mapped to keypad keys; they now
  produce `Minus` and `Slash`.

## [Unreleased]

### Added (Phase R4)

- R4.1: CPUID 0xD sizing, OSXSAVE/XCR0, lazy per-thread FPU areas, eager
  XSAVEC/XSAVEOPT/XSAVE/FXSAVE switching, SSE2 userland, and x87/SSE/AVX
  interleave tests.
- R4.2: per-address-space CPU masks, targeted TLB shootdown, address-space
  locking, per-PML4 switching, explicit user-thread affinity, and a four-thread
  futex/SMP test.
- R4.3 (partial): per-process thread/VMO/mapped/handle/channel/socket limits,
  kill pending flags, IPI/wakeup of target threads, and retire-off-CPU for
  blocked threads. The 10k-process frame baseline remains open.
- ADR-0033 (eager XSAVE) and ADR-0034 (address-space CPU mask).

### Added

- Phase 0 foundation: pinned nightly toolchain, cargo workspace, custom
  `x86_64-centaur-kernel` target, and a bare `chiron` kernel.
- Limine boot integration: serial banner, memory map and HHDM dump, hybrid
  BIOS+UEFI ISO, QEMU runner, and a headless boot smoke test (`qtest`).
- CI (check + boot smoke test) and a docs (mdBook) workflow.
- Architecture decision records and project scaffolding files.
- Phase 1 console and diagnostics: `SpinLock`/`IrqSpinLock`, a full 16550
  serial driver with RX, runtime-filtered `error!`/`warn!`/`info!`/`debug!`/
  `trace!` logging, and a serial + framebuffer console multiplexer.
- Framebuffer text console with PSF1/PSF2 fonts, a cursor, scrolling by row
  copies, and the ANSI SGR subset (reset, bold, 16 foreground/background
  colours).
- Panic handler with a red banner, CPU id, location, frame-pointer backtrace,
  panic-in-panic protection, and QEMU failure exit; `cargo xtask symbolize`
  resolves backtrace addresses. `qtest` now covers a panic case.
- Boot-flow and console/logging book chapters plus ADR-0005 locking strategy.
- Phase 2 CPU setup: fixed GDT/TSS layout, 256-gate IDT, IST stacks for
  `#DF`/NMI/`#MC`, a macro-generated assembly trap entry, and a Rust
  dispatcher with `#PF`/`#DF`/`#MC` diagnostics. `qtest` gains `int3`, deliberate
  `#DE`, timer/RNG markers, and a real double-fault case.
- Phase 2 ACPI and interrupts: RSDP/XSDT/RSDT validation, MADT/HPET/MCFG/FADT
  parsing (no AML), 8259 remap-and-mask, xAPIC/x2APIC, spurious vector, I/O APIC
  redirection with interrupt-source overrides, and a fixed MMIO window.
- Phase 2 time: TSC frequency from CPUID 0x15 or HPET/PIT calibration, a
  monotonic `now_ns()`, a configurable 1000 Hz LAPIC tick, and real log
  timestamps.
- Phase 2 CPU features and randomness: CPUID feature decoding, `EFER.NXE`,
  `CR0.WP`, SMEP/SMAP/UMIP where present, an XSAVE/AVX record for Phase 4, and
  a ChaCha20 fast-key-erasure CSPRNG seeded from RDRAND/RDSEED plus TSC jitter.
- CPU/interrupt and time book chapters plus ADR-0006 time sources.
- Phase 3 physical memory: validated `PhysAddr`/`VirtAddr`/HHDM newtypes and a
  bitmap frame allocator with contiguous allocation, zero-on-alloc, free
  classification, stats, a proptest, and deferred bootloader reclamation.
- Phase 3 virtual memory: four-level page tables with 1 GiB/2 MiB leaves and
  splitting, a W^X-by-construction permission type, PAT cache types, an own
  PML4 with exact section permissions, a write-combining framebuffer window,
  guarded kernel/IST stacks, and a CR3/stack switch that abandons Limine's
  tables.
- Phase 4 threads and context switching: a `PerCpu` record in `IA32_GS_BASE`,
  `current_thread()`/`cpu_id()`, guarded thread stacks, a saved register
  context, a reserved FPU/XSAVE area, an assembly `switch_to`, a new-thread
  trampoline, per-switch `TSS.RSP0` updates, conditional `CR3` writes, one idle
  thread per CPU, and a preemption-disable counter.
- Phase 4 scheduler: preemptive three-class round-robin (realtime/normal/idle)
  with time slices and aging, a four-level timer wheel for `sleep_until` and
  `sleep_ms`, `yield_now`/`block`/`wake`/`spawn_kernel`, and a pure
  `centaur-sched` policy crate with unit and property tests.
- Phase 4 synchronization: ticket spin locks and sleeping `Mutex`, `Semaphore`,
  `WaitQueue`, `Condvar`, `Once`, and `LazyLock`; a debug lockdep-lite checker
  for order inversion, sleeping while holding a spin lock, and IRQ-unsafe use;
  a loom model of the ticket protocol.
- Phase 4 self-tests: 2000 cooperative yields with strict A/B alternation,
  eight-thread fairness, 20-tick sleep accuracy, realtime preemption of a
  spinning normal thread, and mutex/semaphore/condvar/once coverage. `qtest`
  gains the thread markers and a lockdep inversion case (exit 43).
- Phase 4 documentation: threads/context-switching, scheduler, and locking
  chapters plus ADR-0010 scheduler policy.
- Phase 3 heap: slab classes 16..2048 plus page-run large objects, a
  `GlobalAlloc` backend that grows on demand, debug poisoning/red zones/leak
  counters, host tests against a mock arena, and a 10 s qtest stress.
- Phase 3 address spaces: VMA `BTreeMap` with split/merge, demand-zero pages,
  `copy_from_user`/`copy_to_user` with SMAP and an `.ex_table` fixup returning
  `EFAULT`, and host tests for overlap/split/merge/bounds.
- A Memory book chapter plus ADR-0007 (W^X by construction), ADR-0008 (no
  recursive mapping), and ADR-0009 (slab design).
