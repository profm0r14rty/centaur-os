# ADR index

Architecture Decision Records live in `docs/adr/`. Each record states the
context, the decision, and its consequences. Decisions are not deleted when
they change; a later ADR supersedes an earlier one.

| # | Decision | Status |
|---:|---|---|
| 0001 | [Record architecture decisions](./../adr/0001-record-architecture-decisions.md) | accepted |
| 0002 | [Bootloader: Limine](./../adr/0002-bootloader-limine.md) | accepted |
| 0003 | [Language and target](./../adr/0003-language-and-target.md) | accepted |
| 0004 | [Dependency policy](./../adr/0004-dependency-policy.md) | accepted |
| 0005 | [Locking strategy](./../adr/0005-locking-strategy.md) | accepted |
| 0006 | [Time sources](./../adr/0006-time-sources.md) | accepted |
| 0007 | [W^X by construction](./../adr/0007-wx-by-construction.md) | accepted |
| 0008 | [No recursive mapping](./../adr/0008-no-recursive-mapping.md) | accepted |
| 0009 | [Slab allocator design](./../adr/0009-slab-design.md) | accepted |
| 0010 | [Scheduler policy](./../adr/0010-scheduler-policy.md) | accepted |
| 0011 | [Capabilities instead of POSIX ambient authority](./../adr/0011-capabilities.md) | accepted |
| 0012 | [PCIe ECAM and message-signalled interrupts](./../adr/0012-pcie-ecam-and-msi.md) | accepted |
| 0013 | [Driver registry, synchronous block devices, input capabilities](./../adr/0013-driver-model.md) | accepted |
| 0014 | [Capability-relative VFS with no global root](./../adr/0014-capability-relative-vfs.md) | accepted |
| 0015 | [CentaurFS: CoW B+tree with Merkle checksums and snapshots](./../adr/0015-centaurfs-cow-btree.md) | accepted |
| 0016 | [Channels, futexes, and VMO-backed shared memory](./../adr/0016-ipc-channels-futex-vmo.md) | accepted |
| 0017 | [Submission/completion ring design](./../adr/0017-async-ring-design.md) | accepted |
| 0018 | [No-TOCTOU rule for submission entries](./../adr/0018-sqe-no-toctou.md) | accepted |
| 0019 | [Userland size-class heap](./../adr/0019-userland-size-class-heap.md) | accepted |
| 0020 | [Ring-driven async runtime](./../adr/0020-ring-async-runtime.md) | accepted |
| 0021 | [Manifests, policy, and attenuation](./../adr/0021-manifest-policy.md) | accepted |
| 0022 | [Typed shell pipelines](./../adr/0022-typed-shell-pipelines.md) | accepted |
| 0023 | [ABI v9](./../adr/0023-abi-v9.md) | accepted |
| 0024 | [SMP bring-up with Limine's MP request](./../adr/0024-smp-bringup.md) | accepted |
| 0025 | [Own TCP rather than smoltcp](./../adr/0025-tcp-own-vs-smoltcp.md) | accepted |
| 0026 | [Sockets are capabilities](./../adr/0026-socket-as-capability.md) | accepted |
| 0027 | [Speculative-execution mitigations](./../adr/0027-speculative-execution.md) | accepted |
| 0028 | [Hoofprint fixed-record overwrite rings](./../adr/0028-hoofprint-fixed-record-rings.md) | accepted |
| 0029 | [Crash record in a reserved device tail](./../adr/0029-crash-record-tail.md) | accepted |
| 0030 | [Benchmark methodology and statistical reporting](./../adr/0030-benchmark-methodology.md) | accepted |
| 0031 | [Hermetic network tests and repeatable flake evidence](./../adr/0031-hermetic-network-tests.md) | accepted |
| 0032 | [CentaurFS v2: incremental COW, transaction groups, generation reclamation](./../adr/0032-centaurfs-v2-incremental.md) | accepted |
| 0033 | [Eager XSAVE/FXSAVE context switching with lazy allocation](./../adr/0033-eager-xsave.md) | accepted |
| 0034 | [Per-address-space CPU masks for targeted TLB shootdown](./../adr/0034-address-space-cpu-mask.md) | accepted |
| 0035 | [Subtree directory capabilities, rename, and link](./../adr/0035-subtree-directory-capabilities.md) | accepted |
| 0036 | [Manifest v2 grants with scoped network and spawn capabilities](./../adr/0036-scoped-net-and-spawn-grants.md) | accepted |
| 0037 | [Revocable capability delegation trees](./../adr/0037-revocable-capability-trees.md) | accepted |
| 0038 | [Pipe objects and stream negotiation](./../adr/0038-pipe-objects-and-stream-negotiation.md) | accepted |
| 0039 | [Kernel-owned pending ring operations](./../adr/0039-async-ring-operations.md) | proposed |
| 0040 | [Guarded per-device MMIO mappings](./../adr/0040-guarded-mmio-mappings.md) | accepted |
| 0041 | [`_S5` by shape, not by interpreter; multi-I/O-APIC routing](./../adr/0041-s5-scanner-and-multi-ioapic.md) | accepted |
| 0042 | [AHCI as a single-slot, bounce-buffered block device](./../adr/0042-ahci-single-slot-driver.md) | accepted |
| 0043 | [Polled xHCI with boot-protocol HID and one hub level](./../adr/0043-polled-xhci-hid.md) | accepted |
| 0044 | [Kernel-owned boot options and a photo-readable framebuffer log](./../adr/0044-boot-options-and-photo-log.md) | accepted |
| 0045 | [Boot splash rendered by a host-testable graphics crate](./../adr/0045-boot-splash.md) | accepted |
| 0046 | [Product and test images are separate compile-time profiles](./../adr/0046-product-test-image-split.md) | accepted |
| 0047 | [Product PID 1 is boot-config driven, with a PID-1 power broker](./../adr/0047-product-init-and-boot-config.md) | accepted |
| 0048 | [Product qtests drive the real product image, without test markers](./../adr/0048-product-qtests.md) | accepted |
| 0049 | [`xtask run` defaults to a usable product VM](./../adr/0049-xtask-run-defaults.md) | accepted |
| 0050 | [Keep multiprocessor boots in xAPIC mode](./../adr/0050-x2apic-and-smp-bringup.md) | accepted |
| 0051 | [A return trampoline for user thread entries](./../adr/0051-user-thread-return-trampoline.md) | accepted |
| 0052 | [A distinct errno for capability and policy denials](./../adr/0052-capability-denied-errno.md) | accepted |
| 0053 | [CI for a runner without KVM](./../adr/0053-ci-without-kvm.md) | accepted |

## Adding an ADR

1. Pick the next free number.
2. Copy the structure of [ADR-0001](./../adr/0001-record-architecture-decisions.md):
   status, date, context, decision, consequences.
3. Add it to this table and to the relevant chapter.
4. Do not rewrite history: supersede instead.
