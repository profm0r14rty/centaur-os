# 3. Language and target

- Status: accepted
- Date: 2026-11-27

## Context

CentaurOS needs a systems language with strong memory safety and no runtime,
and a compiler target that produces a freestanding, position-independent-free
x86-64 kernel.

## Decision

Write the kernel in Rust (`no_std`, `no_main`) on a pinned nightly toolchain,
with a small amount of Intel-syntax assembly for the few things Rust cannot
express. Define a custom target `targets/x86_64-centaur-kernel.json` with:

- `panic-strategy: abort`, `os: none` (freestanding, no std);
- `disable-redzone: true`, `frame-pointer: always`;
- SSE/MMX/AVX disabled (`soft-float`), so the compiler never emits SIMD;
- `code-model: kernel`, `relocation-model: static` (fixed higher-half link at
  `0xffffffff80000000`), no PIE;
- `linker: rust-lld`, `linker-flavor: gnu-lld`.

`core`/`alloc`/`compiler_builtins` are built from source with `-Zbuild-std`
and `-Zbuild-std-features=compiler-builtins-mem` so the freestanding mem
functions come from compiler-builtins rather than a hand-written C runtime.

## Consequences

- The compiler is forbidden from generating SIMD or red-zone accesses, which
  matters before we save FPU/SSE state or grow the stack safely.
- Frame pointers are always present, keeping stack traces debuggable.
- The fixed link address plus `code-model=kernel` yields simple, predictable
  address translation; KASLR is declared in `limine.conf` but is a no-op for
  this non-relocatable kernel.
- A pinned nightly plus `rust-toolchain.toml` makes builds reproducible.
