# Security overview

CentaurOS treats isolation as a property to be demonstrated, not assumed. The
security model has four layers:

1. **Hardware isolation** — ring 3, NX, SMEP, SMAP, write-protect, KASLR,
   stack canaries, and guarded stacks.
2. **Capability confinement** — no ambient authority; every object is reached
   through a handle whose rights can only shrink.
3. **Memory safety at the boundary** — checked user copies with an exception
   table, bounded lengths, and no `unwrap`/`panic` on user-controlled paths.
4. **Continuous verification** — negative boot tests, fuzzing, Miri, an unsafe
   inventory, `cargo deny`, and `cargo audit`.

```mermaid
flowchart TB
    subgraph Untrusted["Untrusted: ring 3"]
        App["process with a handle table"]
    end
    subgraph Boundary["Kernel boundary"]
        Copy["copy_from_user / copy_to_user<br/>canonical + range checked"]
        Dispatch["syscall dispatcher<br/>no panic on bad input"]
        Rights["rights checks on every object"]
    end
    subgraph Trusted["Trusted: ring 0"]
        Kernel["Chiron kernel"]
    end
    subgraph Hardware["Hardware"]
        Smep["SMEP / SMAP / NX / WP"]
    end
    App -->|"RAX number, six arguments"| Copy
    Copy --> Dispatch --> Rights --> Kernel
    Smep -.->|"fault on violation"| App
```

## What is trusted

- The kernel and the host-testable crates it links.
- Limine and the firmware. Secure Boot is not supported; the boot chain is not
  measured or signed.
- The manifest and policy files in the image, which PID 1 reads before it
  starts services.

## What is untrusted

- Every ring-3 process, including the shell, services, and applications.
- Every pointer, length, handle, and syscall number from userland.
- Network packets and disk contents.
- Input device events.

## Guarantees

- A user pointer that is non-canonical, above the user limit, or unmapped
  returns `EFAULT`; it never dereferences in the kernel.
- A stale or forged handle returns `EBADF`.
- A process cannot gain a right by duplicating or transferring a handle.
- A write to read-only kernel data, a jump to a heap page, or a ring-3 access
  to kernel memory faults.
- A user fault kills the process with `SIGSEGV`; it does not panic the kernel.
- A panic is contained: other CPUs are stopped, the console gets a diagnostic,
  and the flight recorder is written best-effort.

## Limits

- The TCB is large: the kernel is a monolithic Rust binary with drivers and
  filesystems. There is no formal verification.
- Timing side channels and microarchitectural attacks are mitigated only as
  documented in [ADR-0027](../../adr/0027-speculative-execution.md).
- DMA devices are trusted after PCI enumeration; there is no IOMMU
  confinement yet.
- There is no user authentication, login, or multi-user model. PID 1 is the
  root of the capability tree.
- Secure Boot and firmware measurement are out of scope for v0.1.0.

See [Kernel hardening](./hardening.md), [Threat model](./threat-model.md),
[Fuzzing](./fuzzing.md), and the [Unsafe-code inventory](./unsafe-inventory.md).
