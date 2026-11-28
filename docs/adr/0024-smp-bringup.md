# ADR 0024: SMP bring-up with Limine's MP request

## Context

Phase 10 starts the application processors. The bootloader parks them until the
BSP publishes an entry point through `MpInfo::bootstrap`, then hands each one a
`&MpInfo` in `RDI` on a bootloader-provided stack in long mode, with interrupts
disabled and the bootloader's page tables still active.

Three details drive the design:

1. The BSP switches to its own page tables during Phase 3 and, until this
   phase, zeroed the old Limine PML4 as proof that it is unused. A parked AP
   still executes with that PML4, so zeroing it early would triple-fault the AP
   when it is released.
2. Limine allocates the AP stacks in `BOOTLOADER_RECLAIMABLE` memory. The BSP
   may only free that memory after every AP has switched to its own kernel
   stack.
3. Loading a data-segment selector reloads the hidden segment base from the
   GDT. Writing `IA32_GS_BASE` before `lgdt`/`mov gs, ...` therefore loses the
   per-CPU record.

## Decision

* Use Limine's `MpRequest` with `MP_FLAG_X2APIC`, and poll the online mask in
  `smp::init` instead of assuming every AP arrives.
* Each CPU owns a GDT/TSS and an IDT. The TSS carries that CPU's `RSP0` and four
  IST stack tops; the IDT gates select those IST entries. Stacks come from the
  existing guarded-stack allocator, one set per CPU.
* Dense CPU indices are assigned by the BSP and passed in `extra_argument`.
  Index 0 is always the BSP. The index, not the firmware APIC id, is the array
  index and the scheduler's `cpu_id`.
* The AP installs `IA32_GS_BASE` only **after** loading its GDT.
* The AP sets its online bit **after** switching from the Limine stack to its
  idle stack.
* `paging::verify_switch` no longer destroys the old root. A separate
  `paging::release_boot_tables` does that after `smp::init` reports every CPU
  online. `frame::reclaim_bootloader` moves after that point as well.
* APs idle with `hlt` and their local APIC timer masked. They do not enter the
  single run queue: the SMP scheduler is a separate micro-goal.

## Consequences

Boot with `-smp 1, 2, 4, 8` prints the topology and all CPUs reach the idle
loop. `qtest --case smp --smp N` requires `QTEST: smp ok cpus=N`, so a silently
offline AP fails the gate. The BSP waits at most about five seconds (TSC
budget) for stragglers and then continues with a warning.

The old PML4 and the bootloader's reclaimable regions stay reserved slightly
longer than before. That is harmless: the heap is initialised from ordinary
usable memory, and the reservation only delays the frame-accounting message.

## Alternatives considered

* **Start APs before the CR3 switch.** Rejected: the APs need the heap and the
  scheduler, which are built long after the switch.
* **Keep the Limine PML4 forever.** Rejected: it leaks page-table frames and
  defeats the proof that the kernel no longer walks bootloader tables.
* **Share one GDT/TSS and one IDT.** Rejected: `RSP0` and the IST entries are
  per-CPU architectural state.
