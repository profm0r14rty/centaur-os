# Threads and context switching

Phase 4 introduces kernel threads. A thread owns a guarded kernel stack, an
optional user address space, a saved register context, and a scheduling class.
The kernel still has one CPU, but every scheduling decision already goes
through a per-CPU record so the same code will run on more CPUs later.

## Per-CPU state and `IA32_GS_BASE`

The boot CPU installs a `PerCpu` record in `IA32_GS_BASE`:

```text
GS:0x00  cpu_id
GS:0x08  current   -> *mut Thread
GS:0x10  idle      -> *mut Thread
GS:0x18  preempt_disable (nesting counter)
GS:0x1c  need_resched
```

`current_thread()` and `cpu_id()` are single loads from `GS`; they do not take a
lock and are safe from an interrupt handler. `IA32_KERNEL_GS_BASE` is set to
zero and reserved for the future `swapgs` path, when ring 3 will switch between
the user GS base and this kernel record.

The record lives in writable data (`SyncUnsafeCell`), because the fields are
updated by assembly that the compiler cannot see.

## Thread object

```text
Thread
  id              u64, unique for the kernel lifetime
  state           Runnable | Running | Blocked | Dead
  name            String
  stack           base / top / guard page
  saved_rsp       RSP while the thread is not running
  address_space   Option<AddressSpace>
  fpu             4 KiB, 64-byte-aligned XSAVE area (reserved)
  class           Realtime | Normal | Idle
  slice, waited   time-slice and aging counters
  run_ticks       diagnostic counter
```

The FPU area is not touched in Phase 4: kernel threads execute no floating
point and the kernel target does not emit SSE. Reserving it now keeps the thread
layout stable for the later `XSAVE`/`XRSTOR` work.

## Saved stack layout

`switch_to` is a naked assembly routine. It saves the six callee-saved registers
required by the SysV ABI, stores `RSP` into the outgoing thread, loads the
incoming thread's `RSP`, restores the same registers, and returns:

```text
        higher addresses
    +--------------------+
    | return address     |  <- RSP + 48, popped by `ret`
    | saved RBX          |  <- RSP + 40
    | saved RBP          |  <- RSP + 32
    | saved R12          |  <- RSP + 24
    | saved R13          |  <- RSP + 16
    | saved R14          |  <- RSP + 8
 RSP| saved R15          |  <- saved_rsp
    +--------------------+
        lower addresses
```

The routine is:

```text
switch_to(old_rsp: *mut u64, new_rsp: u64)
    push rbx; push rbp; push r12; push r13; push r14; push r15
    mov [rdi], rsp
    mov rsp, rsi
    pop r15; pop r14; pop r13; pop r12; pop rbp; pop rbx
    ret
```

All caller-saved registers are clobbered by the call, exactly as the ABI allows.
The switch runs with interrupts disabled; the scheduler lock is released before
the assembly executes.

## Starting a new thread

A new thread has never executed a `push` frame. Its stack is prepared so that
the first `ret` lands in the trampoline with `R12` holding the entry address:

```text
    +--------------------+
    | entry trampoline   |  <- return slot
    | 0                  |  <- RBX
    | 0                  |  <- RBP
    | entry address      |  <- R12
    | 0                  |  <- R13
    | 0                  |  <- R14
 RSP| 0                  |  <- R15
    +--------------------+
```

The trampoline clears `RBP`, executes `sti` (the switch always leaves interrupts
disabled), calls the entry, and calls `thread_exit` if the entry ever returns.
A thread that exits is marked `Dead`, switches away, and is never selected
again. Its stack and `Thread` object are intentionally leaked: the switch is
still running on that stack.

A user thread cannot use that kernel trampoline: it enters ring 3 directly. The
kernel therefore writes `return_to` into the initial user-stack return slot.
Userland passes its `thread_exit` thunk, so returning from a user thread entry
exits the thread instead of popping `argc` (zero) and taking an instruction
fetch fault at address zero.

## Preemption uses the same switch

When the timer interrupt calls `schedule`, the interrupted thread's full trap
frame remains on its kernel stack. `switch_to` saves one more callee-saved frame
inside the interrupt handler and switches stacks. When the thread is selected
again, `switch_to` returns into `trap_dispatch`, the handler returns to the
assembly stub, and `iretq` restores the original user/kernel context. No special
"preempted" register format is needed.

`TSS.RSP0` is updated on every switch to the incoming thread's stack top.
`CR3` is written only when the two threads have different address-space roots;
kernel threads share the kernel tables, so a kernel-to-kernel switch does not
flush the TLB.

## Idle thread

Each CPU has one idle thread in the `Idle` class. It runs `hlt` in a loop and is
selected only when no realtime or normal thread is runnable. The scheduler still
charges its one-tick slice, so a freshly woken thread preempts it at the next
tick.

## Preemption-disable counter

`percpu::preempt_disable()` returns an RAII guard. The timer continues to count
ticks, age threads, and expire sleepers, but it defers the context switch while
the nesting counter is non-zero. `yield_now` inside such a region records a
reschedule request instead of switching immediately. The counter is per-CPU and
is implemented with two `GS`-relative instructions.

## Limitations

- One CPU. There is no TLB shootdown, no cross-CPU wakeup IPI, and no per-CPU
  run queue yet.
- Thread stacks are leaked on exit; a later phase will reap them after the
  switch.
- The FPU/XSAVE area is reserved but not saved.

## FPU, SSE, and AVX (R4.1)

Each thread owns an `FpuSlot`. The save area is sized from CPUID leaf 0xD and
allocated lazily on the first FPU instruction: a thread without an area runs
with `CR0.TS` set, and the `#NM` handler allocates, initialises (x87 CW `0x037F`,
MXCSR `0x1F80`), restores, and clears `TS`. State is switched eagerly on every
context switch with `XSAVEC`, `XSAVEOPT`, `XSAVE`, or `FXSAVE`. The kernel stays
soft-float; userland is built with SSE2. AVX is enabled only when CPUID advertises
the YMM component and the area covers it. See ADR-0033.
