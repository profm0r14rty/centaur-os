# Symmetric multiprocessing

Chiron starts every application processor through Limine's MP request. This
chapter describes the per-AP boot sequence, the IPI flows, the scheduler, and
the TLB shootdown contract. The lock order itself lives in
[Locking rules](./locking.md).

## Topology and indices

The BSP assigns dense indices (`0..N-1`); index 0 is always the BSP. Each AP
receives its index through `MpInfo::extra_argument` and installs it in its
`PerCpuData` record. `percpu::cpu_id()` returns the dense index,
`percpu::apic_id()` the firmware APIC id. The online and failed masks are
published with Release/Acquire ordering; the BSP waits for the online mask
before it releases bootloader memory.

## Per-AP boot sequence

1. Limine jumps to `smp::ap_entry` on a bootloader stack, with the bootloader's
   page tables and interrupts disabled.
2. Load the kernel root into `CR3`. The kernel image and the bootloader stack
   are both reachable through the HHDM.
3. Install the per-CPU record and `IA32_GS_BASE`. The AP installs GS **before**
   building its GDT because the allocator and TLB paths identify the CPU
   through GS; `gdt::init` preserves the MSR across the segment reload.
4. Allocate four IST stacks and the idle stack. Both come from the guarded
   stack allocator.
5. Build and load a private GDT/TSS and IDT. `TSS.RSP0` starts as the idle stack
   top; the scheduler updates it on every switch.
6. Mirror the BSP's `EFER.NXE`, `CR0.WP`, and `CR4` SMEP/SMAP/UMIP bits.
7. Enable the local APIC with the timer masked, then start the per-CPU periodic
   timer.
8. Switch to the idle stack, set the online bit, and enter the idle loop.

The online bit is set only after the stack switch. Therefore, once the BSP sees
the whole mask, no AP is using a Limine stack or Limine page tables, and the BSP
may zero the old PML4 and reclaim bootloader memory.

## Scheduler

Each CPU has a fixed-capacity FIFO run queue. Selection applies the class and
aging policy to that queue only. `spawn` pins kernel threads to the spawning
CPU, `spawn_on` pins explicitly, and `spawn_unbound` allows migration. User
threads are pinned until address-space activation becomes per-CPU.

Idle CPUs steal half of the busiest neighbour's queue (pull-only, `try_lock` on
one victim, never two queue locks). Every 16 ticks the BSP nudges idle CPUs with
a reschedule IPI when another CPU is overloaded.

Blocking uses one atomic state word with a WOKEN bit:

* the blocker publishes `Blocked`, or observes WOKEN and cancels the sleep;
* the waker either flips `Blocked` to `Runnable` and queues the thread, or sets
  WOKEN so a blocker that has not slept yet cancels.

This closes the lost-wakeup window that a same-CPU `cli` trick covers only on a
single processor. A loom model in `centaur-sched` checks the interleavings.

Exited threads are reaped by the BSP after their final switch (`switched_out`),
which frees the kernel stack, clears the id-table slot, and drops the object.
The 10k-thread stress relies on this.

## IPIs

| Vector | Purpose | Notes |
| ---: | --- | --- |
| `0xF0` | reschedule | sets the target's need-resched flag, bumps its idle flag |
| `0xF1` | unused (TLB is NMI) | reserved |
| `0xF2` | call-function | test/diagnostic only; callee must not sleep, allocate, or log |
| NMI | TLB shootdown and panic-stop-all | works with interrupts disabled |

The reschedule IPI is sent when a thread is woken or created on another CPU.
`sti; hlt` (or `monitor`/`mwait` when available) completes the idle side.

## TLB shootdown

The initiator updates the page-table entry, releases the page-table lock,
flushes its own TLB, bumps a global epoch (AcqRel), and sends NMI to every other
online CPU. A target loads the epoch (Acquire), reloads `CR3`, stores its seen
epoch (Release), and returns. The initiator waits until every target's seen
epoch is at least its own before the caller frees the frame.

NMI is deliberate: page frees happen under allocator locks with interrupts
disabled, and a normal IPI would wait for that critical section. The handler
takes no lock, so it is safe even when the interrupted context holds the heap
or page-table lock. Concurrent shootdowns are safe because the epoch is
monotonic and a later flush also invalidates earlier updates.

Kernel stacks use a local-only flush: their virtual range is monotonic and never
reused, so no other CPU can ever touch those addresses before the frames are
returned.

## Panic stop

The first panicking CPU wins `PANIC_OWNER`, sets `PANIC_STOP`, and broadcasts
NMI. Other CPUs record a stopped bit and halt; the owner waits for the mask with
a bounded TSC budget before printing. A loser that sees another owner halts
without printing.

## Stress and soak

`qtest --case stress --smp N` runs the 10k thread storm, multi-CPU mutex
contention, per-CPU allocator stress, a multi-producer channel test, and the
unmap-while-hammering TLB test. `cargo xtask soak --smp 4` repeats that suite for
five minutes and requires `QTEST: soak ok seconds=300`.

## User threads and targeted TLB shootdown (R4.2)

An `AddressSpace` records the CPUs that may have its root in `CR3`. The
scheduler attaches the incoming space before writing `CR3` and detaches the
outgoing space after switching away. `tlb::flush_mask` targets only that mask;
kernel mappings still use the broadcast `flush_all`. User threads created with
`thread_create` may run on any online CPU; the initial thread of a spawned
process remains on its spawning CPU until the per-space handoff is fully
validated. See ADR-0034.
