# CPU initialization and interrupts

Chiron boots with Limine in 64-bit long mode. Phase 2 turns that minimal
environment into a predictable ring-0 machine: a fixed GDT/TSS layout, a full
IDT, per-exception stacks, APIC interrupt delivery, and a trap dispatcher that
owns every vector.

## Descriptor tables

The GDT layout is fixed because the future `SYSRET` path depends on it:

```text
0x00  null
0x08  kernel code   (ring 0, 64-bit)
0x10  kernel data   (ring 0)
0x18  user data     (ring 3)
0x20  user code     (ring 3)
0x28  TSS           (two 8-byte slots)
```

User data must precede user code: `SYSRET` loads `CS = STAR.SYSRET + 16` and
`SS = STAR.SYSRET + 8`, so the pair is only correct in this order.

The TSS is a 104-byte packed structure. It carries:

* `RSP0`: the current thread's kernel stack top. The scheduler updates it on
  every context switch; before Phase 4 it was the 128 KiB bootstrap stack.
* `IST1`: the 16 KiB double-fault stack.
* `IST2`: the 16 KiB NMI stack.
* `IST3`: the 16 KiB machine-check stack.
* `IST4`: the 16 KiB page-fault stack, so a kernel stack overflow can still be
  reported.

After Phase 3 every stack lives in the kernel stack region with an unmapped
guard page below it; the Phase 2 static arrays are gone.

## IDT and the common trap path

The IDT has 256 interrupt gates. Every gate points at a small assembly stub
generated from one macro in `kernel/src/arch/isr_stubs.s`. The stubs differ only
in whether the CPU pushes an error code:

```text
        CPU / stub                          stack (growing down)
   -------------------+------------------------------------------------
   exception entry    | SS, RSP, RFLAGS, CS, RIP [, ERROR]
   push dummy error   | 0                       (only if the CPU did not)
   push vector        | vector
   common entry       | RAX RBX RCX RDX RBP RSI RDI R8..R15
                      |            ^ RSP = &TrapFrame
```

The common entry:

1. clears the direction flag,
2. saves all fifteen general-purpose registers into the `repr(C)` `TrapFrame`,
3. executes `swapgs` when the interrupted `CS` has RPL 3,
4. aligns the stack to 16 bytes and calls the Rust `trap_dispatch`,
5. reverses `swapgs` under the same `CS` test,
6. restores every register, removes the vector and error code, and executes
   `iretq`.

Because the frame layout is uniform, one dispatcher handles all vectors. It
classifies `#DE`, `#BP`, `NMI`, `#DF`, `#PF`, `#MC`, the timer vector, the
spurious APIC vector, and APIC errors. Anything else is fatal and prints the
whole frame before panicking.

### Fatal diagnostics

* `#PF` prints `CR2`, the decoded error code (present/protection, read/write,
  user/kernel, reserved bit, instruction fetch, protection key, shadow stack,
  SGX), and the faulting `RIP`.
* `#DF` runs on IST1 and prints the full frame even when the interrupted stack
  is unusable.
* `#MC` runs on IST3 and prints the full frame before panicking.

### Interrupt path diagram

```text
 device / CPU exception
          |
          v
   IDT gate (vector N)  --->  isr_stub N
                                 |  push dummy error if needed
                                 |  push N
                                 v
                            isr_common
                                 |  save GPRs -> TrapFrame
                                 |  swapgs if CS.RPL == 3
                                 v
                          trap_dispatch (Rust)
                            |     |      |
                     timer  |     |      |  fatal exception
                     tick   |     |      +--> dump frame, panic
                            |     +---------> #PF: CR2 + decoded error
                            v
                      LAPIC EOI / tick counter
                                 |
                                 v
                            iretq (restore GPRs, CS, RIP, flags)
```

## Legacy PIC and APIC bring-up

The 8259 PIC is remapped to vectors `0x20`/`0x28` and then fully masked. It is
never used again. The local APIC is enabled through `IA32_APIC_BASE`, using
x2APIC MSRs when `CPUID.1:ECX[21]` is set and memory-mapped xAPIC otherwise.
On a multiprocessor boot the kernel deliberately stays in xAPIC mode: Limine
releases parked application processors through the memory-mapped local APIC,
which x2APIC mode disables, so enabling x2APIC first makes AP bring-up fault.
Single-CPU boots still exercise the x2APIC path (the `cpu-max` qtest). A future
phase can promote every CPU to x2APIC after all APs are online.
The spurious vector is `0xFF`, the task priority is zero, APIC errors use
`0xFE`, and the timer vector is `0x40`.

Every I/O APIC in the MADT gets its own guarded uncached mapping, and every
redirection entry starts masked. The MADT entries are sorted by GSI base into
`centaur_acpi::IoApicSet`; an ISA IRQ is first mapped through its interrupt
source override to a GSI, then split by `locate` into the owning I/O APIC and
its pin. The pin is checked against the redirection-table size read from that
I/O APIC's version register. Polarity and trigger mode come from the override
flags. Device drivers unmask entries as they claim interrupts.

The redirection destination is the boot CPU's APIC id in the 8-bit RTE field.
x2APIC ids above 254 cannot be encoded there without interrupt remapping, so
such a platform logs a warning and leaves I/O APIC entries masked; the local
APIC timer and IPIs still work. IPIs themselves are not limited: x2APIC carries
a full 32-bit destination in `ICR[63:32]`, while the xAPIC path rejects ids that
do not fit in `ICR2[31:24]`.

### The MMIO window

Limine's higher-half direct map covers RAM but not the MMIO holes. The kernel
owns a 1 GiB *virtual* window at `0xffff_c000_0000_0000`; nothing is mapped into
it until a device asks. `mmio::ioremap(physical, length, cache_type)` reserves a
range from the `centaur-mmio` allocator, maps the containing pages with the
requested `UC` or `WC` policy, and returns an `IoMapping` that owns the range.

Every mapping has one unmapped guard page before and after the device pages, so
an out-of-bounds register access faults at the edge of that device instead of
hitting the next one. The local APIC, each I/O APIC, the HPET, each ECAM bus,
each virtio capability region, each NVMe register window, and each MSI-X table
are mapped separately. Dropping the `IoMapping` (a driver detach) unmaps the
pages and returns the range to the allocator; unlike stack teardown, device
unmap never hands the physical frames to the RAM frame allocator.

There is no fixed physical alias any more: a 64-bit BAR above 4 GiB is mapped
exactly like a low one. The allocator is allocation-free because the local APIC
is mapped before the kernel heap exists.

## Self-tests

The normal boot runs two recoverable trap tests before enabling interrupts:

* `int3` must return through the `#BP` gate.
* `int 0` with a test hook set must be caught as `#DE` and return.

`cargo xtask qtest` exercises the APIC and timer fallbacks with CPU flags:
`xapic` hides x2APIC, `invtsc`/`no-invtsc` toggle the invariant-TSC bit,
`no-tsc-deadline` hides `CPUID.1:ECX[24]`, and `hpet-off` boots a q35 machine
with no HPET so the PIT calibration path runs.

The `qtest-double-fault` build additionally deliberately corrupts `RSP` and
pushes to it,
  forcing a real `#PF`-while-delivering-`#PF` double fault. The handler runs on
  IST1, prints its diagnostic, and exits QEMU with status 37.

## Symmetric multiprocessing

The kernel requests Limine's MP response and starts every application
processor after the heap, scheduler, and timer exist. The BSP assigns dense
indices (0 is always the BSP) and passes each CPU its index through
`extra_argument`; `percpu::cpu_id()` returns that index, while `apic_id()`
returns the firmware identifier used for interrupts.

Per-CPU bring-up, in order:

1. load the kernel's `CR3`;
2. allocate four guarded IST stacks and the idle stack, then build that CPU's
   GDT/TSS and IDT;
3. install `IA32_GS_BASE` (after the GDT load, which resets the hidden GS base);
4. mirror the BSP's `EFER.NXE`, `CR0.WP`, and `CR4` protection bits;
5. enable the local APIC with the timer masked;
6. switch to the idle stack and set the online bit.

The online bit is set only after the stack switch. The BSP waits for the whole
mask before zeroing the abandoned Limine page tables and reclaiming bootloader
memory, so no AP is ever running on a bootloader stack or page table when that
memory is released. A boot prints `SMP: cpu N online` for each CPU and finishes
with `SMP: N of M CPUs online, mask 0b...`.

Application processors join the scheduler after the SMP micro-goal: each owns a
run queue, a periodic timer, and an idle loop (`hlt`, or `mwait` when present).

## Known limitations

* NMI and machine-check handlers are fatal and untested by the gate; there is
  no machine-check bank decoder.
