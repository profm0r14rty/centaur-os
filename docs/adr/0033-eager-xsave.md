# ADR-0033: Eager XSAVE/FXSAVE context switching with lazy allocation

- Status: accepted
- Date: 2026-12-01

## Context

Userland is built with SSE2, and the kernel may run a user thread on any CPU.
The x87, SSE, and AVX register file is therefore a per-thread resource. Saving
and restoring it lazily (restoring only on the next FPU instruction) has a
history of information-leak and speculation bugs, and a fixed 4 KiB area wastes
memory at scale.

## Decision

- Decode x87/SSE/AVX support from CPUID leaf 0xD once, enable `CR4.OSFXSAVE`,
  `CR4.OSXMMEXCPT`, and `CR4.OSXSAVE`, and program `XCR0` to x87|SSE|AVX (AVX
  only when both CPUID and the YMM state bit say so).
- Size each thread's area from the post-`XSETBV` `CPUID.0xD:0:EBX` answer,
  rounded to 64 bytes, and allocate it lazily on the first FPU instruction
  (`CR0.TS` + `#NM`).
- Switch the state eagerly on every context switch: `XSAVEC` > `XSAVEOPT` >
  `XSAVE` > `FXSAVE`. Only allocation is lazy.
- Initialise x87 control word to `0x037F` and MXCSR to `0x1F80`.
- Keep the kernel target soft-float; build userland with SSE2 instead.

## Consequences

The kernel never executes FPU code. A thread that never uses the FPU pays no
area, but takes one `#NM` on first use. `XCR0` must be mirrored on every AP. The
design depends on the kernel not being compiled with SSE; the soft-float target
and a kernel `#NM` fatal path enforce that.

## Alternatives rejected

- Lazy restoration for security reasons.
- One fixed 4 KiB area per thread.
- Allocating at thread creation (violates the requested lazy allocation).
- FNSAVE (slow, no SSE).
