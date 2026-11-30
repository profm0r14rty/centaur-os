# Debugging with gdb

QEMU can expose a gdb stub. CentaurOS builds with line tables in release, so a
panic address can be resolved to `file:line` even without a debug build.

## Start QEMU paused

```sh
cargo xtask run --gdb --accel tcg
```

`--gdb` adds `-s -S`: the stub listens on `localhost:1234` and the CPU waits
for `continue`. The ISO is rebuilt first. KVM works too (`--accel kvm --cpu
host`); use hardware breakpoints in both modes.

## Attach

```sh
gdb target/x86_64-centaur-kernel/release/chiron
```

In the gdb prompt:

```text
(gdb) set architecture i386:x86-64
(gdb) target remote :1234
(gdb) hbreak _start
(gdb) continue
```

Use a hardware breakpoint (`hbreak`) for early boot: software breakpoints need
writable memory and the kernel text is mapped read-only.

Useful symbols and locations:

| Symbol / address | Meaning |
| --- | --- |
| `_start` | first Rust instruction after Limine |
| `kmain` | early boot on Limine's stack |
| `kmain_after_switch` | boot on the kernel's own page tables |
| `syscall_entry` | assembly `SYSCALL` entry |
| `syscall_dispatch` | Rust syscall dispatcher |
| `trap_dispatch` | common interrupt handler |
| `switch_to` | context-switch assembly |

## Kernel addresses and KASLR

The kernel is a static PIE and Limine applies a random slide. In a debug/test
build the kernel prints its base; in a release image you can compute the load
base from the `ExecutableAddress` request or read the page tables. When gdb
reports an address that does not match the ELF, subtract the slide.

`cargo xtask symbolize` resolves an address from a panic report:

```sh
cargo xtask symbolize 0xffffffff80003fcb
```

It uses `llvm-symbolizer` from the pinned toolchain and the release kernel's
line tables, so it works after the fact.

## Debugging a triple fault

A triple fault reboots or exits QEMU before any Rust code can print. Add
`-d int,cpu_reset` to QEMU (via a wrapper script) or attach gdb and single-step
the `#DF` path. The kernel routes `#DF`, NMI, `#MC`, and `#PF` through IST
stacks precisely so a stack overflow still produces a diagnostic.

## Debugging userland

Userland runs at CPL 3 with its own address space. To debug it:

1. Boot an interactive image with `cargo xtask run --gdb`.
2. Let the kernel reach the shell.
3. In gdb, use `info registers cr3` to identify the process page table, or set
   a breakpoint on the syscall entry and inspect the frame.

The `trace` tool is often faster than a debugger for ordering bugs:

```text
centaur> trace on
centaur> trace dump
centaur> trace dump --chrome > /tmp/trace.json
```

Open the Chrome trace in `chrome://tracing` or Perfetto. See
[Tracing](../tracing.md).

## Serial console

The kernel logs to COM1 at 115200 8N1. With `-serial stdio`, QEMU forwards it
to the terminal; `cargo xtask qtest` stores it in `target/qtest-<case>.log`.
When a boot hangs, the last serial line is usually the most useful clue.

## Common problems

- **gdb cannot connect** — QEMU is not running, or another process owns port
  1234. `--gdb` uses the default port; stop stale QEMU processes first.
- **Breakpoint never hits** — the symbol is in a discarded section or the
  address needs the KASLR slide applied. Use `hbreak` and check the load base.
- **Panic backtrace has `??`** — build with `debug = "line-tables-only"` (the
  release profile already does) and use the matching `chiron` ELF.
