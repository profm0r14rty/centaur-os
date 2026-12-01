# Threat model

This document describes what CentaurOS protects, who can attack it, where the
trust boundaries are, and what it explicitly does **not** defend against. It is
a living document: update it when a subsystem gains a new entry point.

## Assets

| Asset | Why it matters | Primary owner |
|---|---|---|
| Kernel integrity | Arbitrary ring-0 code defeats every other control | kernel |
| Kernel confidentiality | Keys, page tables, other processes' memory | kernel |
| Process isolation | A process must not read/write/execute another's memory | MMU + syscalls |
| Capability rights | The only authority a process has | `centaur-cap` + syscalls |
| Filesystem contents | User documents, service binaries, manifests | `centaur-fs` |
| Snapshots | Rollback must not resurrect deleted secrets or corrupt state | `centaur-fs` |
| Network identity/sockets | Spoofing, data injection, port hijack | `centaur-net` + sockets |
| Device DMA buffers | A device must not overwrite arbitrary RAM | drivers + allocator |
| Boot chain | A modified kernel or initramfs owns the machine | Limine + ISO |
| Test/fuzz evidence | Regressions must be visible before release | `xtask`, CI |

## Attackers

| Attacker | Capability | Entry points |
|---|---|---|
| **A1: Malicious user process** | Ring 3, arbitrary syscall arguments, its own address space, CPU time | syscalls, ring SQEs, futex, signals, sockets, filesystem paths |
| **A2: Malicious file/disk image** | Controls bytes parsed by the VFS, ELF loader, manifest/policy parser | CentaurFS image, cpio archive, `/bin/*`, `/etc/*.toml` |
| **A3: Network peer** | Sends arbitrary Ethernet/IP/TCP/UDP/DHCP/DNS bytes | virtio-net, socket API |
| **A4: Malicious device/firmware** | DMA and MMIO; may ignore driver expectations | PCIe, virtio, NVMe, PS/2, HPET/APIC |
| **A5: Local physical attacker** | Reboots, edits the ISO/disk, cold boot | boot media, firmware |
| **A6: Supply-chain attacker** | Compromised crate, toolchain, or CI action | `Cargo.lock`, GitHub Actions, Limine download |
| **A7: Co-resident side channel** | Same physical core, cache/TLB observation | speculative execution, caches |

## Trust boundaries

```
  +----------------------------- hardware / firmware -----------------------------+
  |  CPU, RAM, PCIe devices, Limine, OVMF                                          |
  +------------------------------------+-------------------------------------------+
                                       |  boot handoff (trusted at boot)
  +------------------------------------v-------------------------------------------+
  |  ring 0: Chiron kernel                                                         |
  |  +----------------+  +----------------+  +----------------+  +--------------+  |
  |  | memory/paging  |  | scheduler      |  | syscall table  |  | drivers/DMA  |  |
  |  +----------------+  +----------------+  +-------+--------+  +------+-------+  |
  |                                                   |                  |          |
  +---------------------------------------------------|------------------|----------+
                                                      | copy_from/to_user| MMIO/DMA
  +---------------------------------------------------v------------------v----------+
  |  ring 3: processes, services, shell                                             |
  |  one capability table per process; no ambient authority                        |
  +------------------------------------+-------------------------------------------+
                                       |  filesystem image / network frames
  +------------------------------------v-------------------------------------------+
  |  untrusted bytes: CentaurFS, cpio, ELF, manifests, Ethernet/IP/TCP/UDP/DHCP/DNS |
  +--------------------------------------------------------------------------------+
```

Two boundaries deserve emphasis:

1. **Ring 3 → ring 0** is crossed only through the syscall entry and the async
   ring. Every pointer, handle, length, and opcode is validated on the kernel
   side of the boundary; user memory is never trusted after validation because
   another thread can mutate it.
2. **Untrusted bytes → parser** is crossed by files, manifests, and packets.
   Parsers are `#![forbid(unsafe_code)]` where possible, are fuzzed, and return
   errors rather than panicking.

## STRIDE per subsystem

Legend: **S**poofing, **T**ampering, **R**epudiation, **I**information
disclosure, **D**enial of service, **E**levation of privilege.

### Boot and image loading

| Threat | Control | Residual risk |
|---|---|---|
| S: a different kernel is booted | Limine config is part of the image; no remote boot | A5 can replace the ISO |
| T: initramfs or disk modified | CentaurFS Merkle checksums; ELF validation | No signature; A5/A6 can replace both |
| I: KASLR base leaks | Base printed only in debug/test builds | Timing/physical side channels remain |
| D: corrupt image prevents boot | Parser errors are reported, not panics | Boot loop is possible |
| E: bootloader hands off in a bad state | Fixed Limine protocol revision, validated responses | Limine is trusted |

### CPU, traps, and exceptions

| Threat | Control | Residual risk |
|---|---|---|
| T: IDT/GDT overwritten | Tables in kernel `.data`; W^X; WP enabled | A ring-0 bug bypasses all |
| I: registers leak across processes | Trap frame is rebuilt per entry; FPU area reserved | FPU/XSAVE context is not yet saved |
| D: exception storm | Fatal exceptions panic with diagnostics; IST for #DF/#PF/#MC | No rate limiting |
| E: user triggers a kernel fault | User faults kill the process with SIGSEGV; kernel faults panic | A kernel bug reachable from user input is still ring 0 |

### Memory and paging

| Threat | Control | Residual risk |
|---|---|---|
| S: user pointer aliases kernel memory | Canonical low-half check, `USER_SPACE_END`, page-table U/S | Per-process address-space limit is coarse |
| T: user writes kernel memory | SMAP + user/supervisor bits + `copy_*_user` only | SMAP absent on old CPUs (logged) |
| I: freed frame reused with old data | Zero on allocation **and** on free | Device DMA may still hold stale data |
| D: unbounded allocation | Bitmap allocator, heap classes, syscall caps | No per-process memory quota |
| E: W^X bypass | `Permissions` has no writable+executable constructor; NX on data/heap | A ring-0 bug can reprogram page tables |
| E: executing user/heap memory | SMEP, NX; negative qtest cases | SMEP/NX absent on some CPUs |

### Scheduler and threads

| Threat | Control | Residual risk |
|---|---|---|
| S: thread impersonates another | Threads carry an owning process pointer; handles are per process | No thread credentials beyond the process |
| T: run-queue corruption | IRQ-safe locks, per-CPU queues, stress suite | Single-writer assumptions in some paths |
| I: stale register/stack data | Guarded kernel stacks, zeroed frames | Stack memory is not scrubbed on reuse |
| D: CPU starvation | Priority classes, aging, preemption | Realtime threads can starve normal ones |
| E: user thread gains kernel stack | Separate ring-3 stack; kernel stack only via trap/syscall | A kernel stack overflow is a panic |

### Capabilities and handles

| Threat | Control | Residual risk |
|---|---|---|
| S: forge a handle | 64-bit `(index, generation)`; generation checked in constant time | An attacker who can read another process's table wins |
| T: stale handle aliases a new object | Generation bumps on every drop; host proptest | 32-bit generation wrap after 2^32 reuses |
| R: deny an operation | No audit log for denied capability use | Only debug logs |
| I: enumerate another process's objects | Handles are per-process; no global namespace | `cap_info` reveals kind/rights of owned handles |
| D: exhaust the handle table | Table grows with the heap | No hard per-process cap |
| E: confused deputy / rights amplification | `dup`/`restrict` intersect rights; spawn transfers only listed caps | A service that is *given* broad rights can misuse them |
| E: a delegated capability cannot be taken back | Delegation tree + `cap_revoke` invalidates the whole subtree, including channel and spawn copies | A revoke racing an in-flight syscall lets that one operation finish |
| I: a capability holder enumerates the global tree | Subtree directory roots, no parent pointer, `..` bounded at the root | A writable parent capability is itself broad authority |

### Syscalls and usercopy

| Threat | Control | Residual risk |
|---|---|---|
| S: syscall from the wrong process | Current thread → process; handles resolved in that table | Kernel threads have no process |
| T: TOCTOU on user pointers | Each syscall copies once into kernel memory, then validates/uses the copy; ring SQEs copied per entry | A pointer used twice without a copy is a bug |
| I: kernel data copied to user | Only explicit `copy_to_user` of requested object data | A confused syscall could copy too much |
| D: huge length/pointer | `MAX_USER_COPY`, checked range, `USER_SPACE_END` | Some paths do bounded chunking (4 KiB) |
| E: bad argument corrupts kernel | Validation + `.ex_table` fixups; fuzzed with sysfuzz | A missing validation is a ring-0 bug |

### ELF loader and process creation

| Threat | Control | Residual risk |
|---|---|---|
| T: malformed ELF | `centaur-elf` checked parser, W+X rejection, fuzzed | Loader maps only PT_LOAD it understands |
| I: kernel pointers exposed via auxv | Fixed auxv (page size, entry, null) | No random secret in auxv |
| D: enormous segment | Bounds and allocation failures return errors | A valid large image can consume memory |
| E: execute a writable segment | W^X type + permission mapping | No code signing |

### VFS and CentaurFS

| Threat | Control | Residual risk |
|---|---|---|
| S: path escapes a capability root | Capability-relative open; canonical components; `..` bounded at the root | Symlinks are not implemented, so no symlink escape yet |
| T: rename/link moves an entry out of a subtree | Both directory capabilities need `WRITE`; each side resolves under its own root | A process already holding a writable parent may move entries |
| T: disk corruption | Merkle/CRC verification on read; scrub and fsck paths | No redundancy; a bad block loses data |
| I: deleted data resurrected by rollback | Snapshots are explicit; rollback is an operator action | Snapshots retain old contents by design |
| D: full disk | Allocations return errors; writeback flushes | No quota per user |
| E: manifest/policy escalation | Policy intersection, `..` rejection, optional-grant reduction | Manifests are unsigned; root-owned config is trusted |

### IPC, channels, and async rings

| Threat | Control | Residual risk |
|---|---|---|
| S: send as another process | Channel endpoints are capabilities | A transferred endpoint can be used by the receiver |
| T: ring buffer TOCTOU | Kernel copies each SQE once into a private `[u8; 64]`; value-typed decode | Registered buffer contents can change between copy and use |
| I: read another channel | No shared channel table; only held endpoints | Log service sees what children send it |
| D: fill a queue | Bounded queues; `EAGAIN`/`EPIPE` | No fair-share between senders |
| E: SQE asks for more rights | Handle + rights checked per operation | A bug in one opcode is ring 0 |

### Networking and sockets

| Threat | Control | Residual risk |
|---|---|---|
| S: spoofed peer | TCP sequence/ack validation, ARP cache, DHCP xid | No IPsec/TLS; DNS is unauthenticated |
| T: packet corrupts state | Sans-I/O parsers with bounds checks, fuzzed; checksums verified | No full reassembly; fragments dropped |
| I: socket data to wrong process | Sockets are capabilities; dispatch by endpoint + handle | A shared socket handle is shared authority |
| D: SYN/queue flood | Socket table cap (32), one-connection listener backlog | No SYN cookies or rate limiting |
| E: raw packet injection | No raw sockets; only TCP connect/listen/send/recv | A compromised `Net` capability can open many sockets |
| E: connect outside the granted scope | `Net` carries `CIDR:port` remote rules and listen ports; every connect/bind/listen/accept checks its scope | A legacy `net = true` grant is intentionally unrestricted |
| E: spawn an unlisted program | `Spawn` capability path allowlist; non-PID-1 `proc_spawn` requires it | The check is path-based, not a hash of the executable bytes |

### Drivers, DMA, and devices

| Threat | Control | Residual risk |
|---|---|---|
| S: device impersonation | PCI vendor/device match, BAR sizing, capability walk | No IOMMU; a malicious device is trusted |
| T: DMA overwrites kernel | DMA buffers are contiguous, owned, and freed explicitly | **No IOMMU**: A4 can DMA anywhere |
| I: device reads unrelated RAM | Drivers program only their own buffers | Malicious device ignores that |
| D: device never completes | Timeouts; chains leaked rather than reused | Repeated timeouts can exhaust a queue |
| E: MMIO write to kernel memory | Device window is UC/NX and maps only device BARs | A malicious BAR can point anywhere |

### Userland services and policy

| Threat | Control | Residual risk |
|---|---|---|
| S: service claims another identity | Service name from `/etc/services`; manifest by name | No cryptographic identity |
| T: service modifies its manifest | Root filesystem is read-only in the current image | A writable root would allow it |
| I: service reads secrets | The launcher transfers a subtree capability per granted path, never the root | A broad `fs_read = ["/"]` grant is still broad |
| D: crash loop | Init restarts `crasher` with bounded attempts and backoff | Other services are not supervised |
| E: service escalates | `attenuate` intersects requested with policy; tests cover `..`, sibling paths, unlisted ports, and extra programs | An unsigned manifest from a compromised root is trusted |
| R: denials are invisible | Every denial is logged to the log service as `(capability, requested)` | A compromised log service can drop records |

## What CentaurOS does NOT defend against

- **No IOMMU.** A malicious PCIe device or firmware can DMA over kernel
  memory. The driver model isolates *cooperating* devices, not hostile ones.
- **No code signing or measured boot.** Anyone who can replace the ISO, kernel,
  initramfs, or disk image can run their own kernel. KASLR is not integrity.
- **No cryptographic filesystem encryption or authentication.** CentaurFS
  checksums detect accidental corruption; they are not a MAC and do not hide
  contents from someone with the disk.
- **No user authentication.** There are no passwords, sessions, or UIDs. Any
  process that holds a capability may use it.
- **No network security protocols.** There is no TLS, IPsec, DNSSEC, or
  authenticated DHCP/DNS. A network attacker can spoof peers at the IP layer.
- **Speculative-execution side channels are only partially mitigated.** See
  ADR-0027 for the exact list; cross-core/cross-process cache attacks are out
  of scope for the current single-address-space-per-process design.
- **No physical-attack resistance.** Cold boot, DMA, bus snooping, and firmware
  implants are out of scope.
- **No formal verification.** The unsafe inventory and fuzzing reduce risk;
  they do not prove absence of bugs.
- **No resource quotas.** A process can allocate memory, handles, sockets, and
  CPU until global limits are reached; the scheduler's realtime class can
  starve normal work.
- **No multi-tenant isolation claim.** All processes run on one machine with a
  single kernel; a kernel bug is a full compromise.
- **The spawn allowlist is path-based.** A process that can already read
  arbitrary binaries and construct a VMO can present the allowed path name with
  different bytes. A future change should bind the capability to an executable
  digest.
- **Revocation does not interrupt an in-flight syscall.** It invalidates the
  handle for the next resolve; a thread already inside an operation completes
  that operation.
- **Not audited.** This is pre-release research software.
