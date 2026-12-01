# Architecture overview

CentaurOS separates policy from mechanism. Pure logic lives in host-testable
`no_std` crates; the kernel owns hardware state, page tables, and the assembly
entry paths. The userspace boundary is a small, versioned ABI with capability
handles instead of global names.

## Layers

```mermaid
flowchart TB
    subgraph L4["Userspace"]
        Apps["applications, shell, services"]
        Lib["centaurlib: heap, files, threads, async, net"]
    end

    subgraph L3["Kernel interface"]
        ABI["centaur-abi: syscall numbers, errors, repr(C) structs"]
        Caps["capability handle tables and rights"]
        Rings["submission/completion rings"]
    end

    subgraph L2["Kernel services"]
        Proc["processes and threads"]
        Sched["scheduler + timer wheel"]
        VM["address spaces, VMAs, usercopy"]
        FS["VFS + CentaurFS + tmpfs"]
        IPC["channels, signals, futexes, VMOs"]
        Net["ARP, IPv4, UDP, DHCP, DNS, TCP"]
        Trace["Hoofprint rings + crash record"]
    end

    subgraph L1["Platform"]
        MM["frame allocator, page tables, heap"]
        CPU["GDT/IDT, APIC, SMP, time, RNG"]
        Drv["PCI, virtio-blk/net, NVMe, PS/2, RTC"]
    end

    Apps --> Lib --> ABI
    ABI --> Caps
    ABI --> Rings
    Caps --> Proc
    Caps --> FS
    Caps --> IPC
    Caps --> Net
    Rings --> FS
    Rings --> IPC
    Rings --> Net
    Proc --> Sched
    Proc --> VM
    Sched --> CPU
    VM --> MM
    FS --> Drv
    Net --> Drv
    Trace --> CPU
    Drv --> MM
```

## The capability model

Every kernel object is referenced by a 64-bit handle. The low 32 bits index a
per-process slot and the high 32 bits are a generation counter, so a stale
handle can never alias a new object. A handle carries a rights bitmask
(`READ`, `WRITE`, `MAP`, `TRANSFER`, `CONNECT`, `TRACE`, and so on). The two
invariants are:

1. `cap_dup` and transfer can only intersect rights, never add them.
2. Dropping the last handle to an object releases it; no raw pid, fd, or global
   path bypass exists.

```mermaid
flowchart LR
    P["process A handle table"] -->|"handle 7 gen 3<br/>READ|WRITE"| F["File object"]
    P -->|"handle 9 gen 1<br/>SEND|RECV"| S["Socket object"]
    P -->|"handle 2 gen 8<br/>READ|MAP"| V["VMO object"]
    Q["process B handle table"] -->|"handle 4 gen 2<br/>READ"| V
    F --> CFS["CentaurFS node"]
    S --> TCP["TCP socket state"]
    V --> FR["physical frames"]
```

See [Capabilities](./capabilities.md), [System calls and ABI](./syscalls.md),
and ADR [0011](./../adr/0011-capabilities.md).

## Address space

The kernel lives in the higher half at `0xffffffff80000000`; userspace owns the
lower half. The kernel image is mapped RX/R/RW with no writable-executable
alias, and the direct map of physical memory is RW+NX.

```text
0x0000_0000_0000_0000  user text, data, heap, stacks (demand-zero VMAs)
0x0000_7fff_ffff_ffff  end of user space
0xffff_8000_0000_0000  HHDM: all physical memory, RW+NX
0xffff_b000_0000_0000  framebuffer window, WC+NX
0xffff_c000_0000_0000  MMIO window: per-device guarded mappings, UC/WC+NX
0xffff_d000_0000_0000  kernel stacks (guard page + body)
0xffff_e000_0000_0000  kernel heap, pages on demand
0xffff_ffff_8000_0000  kernel image
```

Page tables are ordinary four-level x86-64 tables reached through the HHDM,
not a recursive mapping. A leaf can be split from 1 GiB to 2 MiB to 4 KiB on
demand. See [Memory](./memory.md).

## Processes and scheduling

A process owns an address space, a handle table, and one or more threads. Each
CPU has a run queue and an idle thread; the policy prefers realtime over normal
over idle and ages normal threads to bound starvation. A periodic LAPIC timer
drives slices, sleeping timers, and preemption. IPIs handle rescheduling and
TLB shootdown.

```mermaid
stateDiagram-v2
    [*] --> Runnable: spawn
    Runnable --> Running: scheduled
    Running --> Runnable: slice expired / yield
    Running --> Blocked: wait on channel, futex, timer
    Blocked --> Runnable: wake / timeout
    Running --> Zombie: exit
    Zombie --> [*]: parent waits
```

See [Threads](./threads.md), [Scheduling](./scheduler.md), and
[SMP](./smp.md).

## Storage and IPC

CentaurFS is a copy-on-write B+tree with CRC32C Merkle checksums, extents,
retained-root snapshots, and a write-back page cache. The VFS is
capability-relative: a path is resolved from a directory handle, and `..` can
never climb above that handle.

Channels move messages and capabilities between processes. VMOs provide shared
memory, futexes provide compare-and-wait, and submission/completion rings batch
file, channel, socket, and timer operations. Ring SQEs are copied into kernel
memory before validation, so userspace cannot change a request after it is
checked.

See [Filesystems](./filesystems.md), [CentaurFS](./centaurfs.md), and
[IPC and shared memory](./ipc.md).

## Networking

`centaur-net` is a sans-I/O protocol crate: callers pass time and bytes in and
receive actions out. The kernel binds it to a virtio-net device and exposes
sockets as capabilities. TCP implements NewReno, RFC 6298 retransmission
timers, out-of-order reassembly, delayed ACK, Nagle, and TIME-WAIT. See
[Networking](./networking.md).

## Observability

Hoofprint records fixed 32-byte events into per-CPU overwrite rings without
allocating, blocking, or taking a lock. A panic writes the last events per CPU
to the console and, when a CentaurFS device has a reserved tail, to a crash
record that the next boot can read with `crashlog`. See
[Tracing](./tracing.md).

## Design constraints

- Two external kernel dependencies only: `limine` and `bitflags`. Everything
  else is in-tree.
- No `unwrap`/`expect`/`panic` on paths reachable from user input or
  interrupts.
- Every `unsafe` block has a `SAFETY` comment and a safe wrapper.
- The kernel is a static PIE with KASLR, stack canaries, SMEP/SMAP/NX/WP, and
  zero-on-free frames.
- The ABI is versioned in `centaur-abi`; numbers are never reused.
