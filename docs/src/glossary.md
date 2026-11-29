# Glossary

| Term | Meaning |
| --- | --- |
| **ABI** | Application binary interface: the syscall numbers, calling convention, error values, and `repr(C)` structs shared by kernel and userland. |
| **AP / BSP** | Application Processor / Bootstrap Processor. The BSP boots first; APs are released later. |
| **Capability** | A handle to a kernel object plus a rights mask. The only way to act on an object. |
| **CentaurFS / CFS** | The copy-on-write B+tree filesystem with CRC32C Merkle checksums and snapshots. |
| **CQE / SQE** | Completion queue entry / submission queue entry in an async ring. |
| **Chiron** | The CentaurOS kernel. |
| **CoW** | Copy-on-write: new versions are written to free blocks and the root is switched atomically. |
| **CSPRNG** | Cryptographically secure pseudo-random number generator (ChaCha20 fast-key erasure). |
| **CQ / SQ** | Completion queue / submission queue. |
| **\#DF** | Double fault: an exception while delivering an exception. Routed to an IST stack. |
| **EFAULT** | `errno` 14, bad address: a user pointer failed validation or faulted. |
| **EIO** | `errno` 5, input/output error. |
| **Futex** | Fast userspace mutex: `wait_on`/`wake` on a user address. |
| **HHDM** | Higher-half direct map: a kernel mapping of all physical memory. |
| **Hoofprint** | The fixed-record, per-CPU tracing facility and panic flight recorder. |
| **IPC** | Inter-process communication: channels, signals, futexes, and VMOs. |
| **IST** | Interrupt Stack Table: alternate stacks for `#DF`, NMI, `#MC`, and `#PF`. |
| **KASLR** | Kernel address space layout randomization; Limine relocates the static PIE. |
| **KVM** | Linux's hardware-assisted virtualization accelerator for QEMU. |
| **LAPIC / IOAPIC** | Local / I/O Advanced Programmable Interrupt Controller. |
| **Limine** | The bootloader used by CentaurOS on BIOS and UEFI. |
| **Merkle checksum** | A checksum over a block that includes the checksums of its children. |
| **MSI-X** | Message-signalled interrupts, used by PCIe devices. |
| **PML4** | Page-map level 4, the root of the x86-64 four-level page table. |
| **qtest** | `cargo xtask qtest`: boots the real ISO under QEMU and checks serial markers plus the exit code. |
| **RCU-like** | Not used in CentaurOS; the project uses explicit locks and epochs instead. |
| **Ring** | Submission/completion ring for batched async operations. |
| **Sans-I/O** | Protocol code that takes bytes and time as input and returns actions, with no sockets or clock. |
| **SMAP / SMEP** | Supervisor Mode Access/Execute Prevention: the kernel cannot touch user pages without `STAC` or execute them. |
| **SMP** | Symmetric multiprocessing: all CPUs run the same kernel. |
| **Spin lock** | A lock that busy-waits; CentaurOS uses ticket locks with an IRQ-safe wrapper. |
| **TCG** | Tiny Code Generator: QEMU's software emulation mode (no KVM). |
| **TLB shootdown** | Invalidating a translation on other CPUs after changing a page table. |
| **TSC** | Time-Stamp Counter, the x86 cycle counter used as the fast monotonic clock. |
| **Usercopy** | `copy_from_user`/`copy_to_user`, bounded copies with an exception-table fixup. |
| **VFS** | Virtual filesystem: the capability-relative node interface. |
| **VMO** | Virtual memory object: a shareable, mappable region of zeroed memory. |
| **W^X** | No page is both writable and executable. Enforced by the page-table API. |
| **x2APIC** | The MSR-based APIC interface, used when the CPU supports it. |
