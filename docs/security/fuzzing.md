# Fuzzing and dynamic testing

CentaurOS combines host fuzzing of pure parsers with an in-guest syscall
fuzzer. The goal is different from unit tests: these tools are allowed to feed
hostile bytes and hostile arguments, and the only acceptable outcomes are a
clean return, a documented error, or a deliberately killed user process.

## cargo-fuzz targets

The `fuzz/` directory is a standalone workspace so `libfuzzer-sys` never enters
the kernel or userland dependency graph. Each target has a committed seed
corpus under `fuzz/corpus/<target>/`.

| Target | Input | What must hold |
|---|---|---|
| `elf_parse` | arbitrary bytes | `Elf::parse` is total; malformed input is an error |
| `manifest_parse` | UTF-8 | manifest and policy parsers never panic |
| `cfs_mount` | ≥1 KiB image | mount/scrub/snapshot/stat never panic or read out of bounds |
| `net_parse` | arbitrary frame | Ethernet/ARP/IPv4/ICMP/UDP/DHCP/DNS/TCP parsers are total |
| `tcp_segment` | arbitrary bytes | parsed header length is within 20..=60 and within the input |
| `shell_parse` | UTF-8 | lexer/parser/editor never panic; accepted input parses or errors |
| `ring_sqe` | 64 bytes | decode/validate is total; well-formed entries round-trip |

Run one target locally:

```sh
cd fuzz
cargo fuzz run ring_sqe -- -max_total_time=60
```

The weekly `Fuzz` workflow runs every target for five minutes on the pinned
nightly and uploads crash artifacts.

## Miri

CI runs `cargo miri test` over every host-testable crate (see `ci.yml`). Miri
uses strict provenance and disables isolation. `centaur-lock` is the only
exception: its IRQ-safe wrappers execute inline assembly, which Miri does not
model; the lock protocols are covered by the loom models instead.

Miri catches undefined behaviour in `unsafe` code that unit tests may not
exercise: invalid pointer provenance, aliasing violations, and out-of-bounds
accesses inside raw-pointer code.

## sysfuzz

`sysfuzz` is a ring-3 program that issues random system calls with random and
hostile arguments for a fixed duration. Its arguments mix:

- invalid handles (0, huge values, kernel addresses);
- non-canonical and kernel pointers;
- zero, huge, and `u64::MAX` lengths;
- a known-valid scratch buffer, to exercise the copy paths;
- syscall numbers inside and above the ABI range.

Destructive and blocking calls (`exit`, `shutdown`, `reboot`, `kill`,
`proc_spawn`, `thread_create`, blocking waits/accepts) are excluded so a
random argument cannot end the run. Everything else is fair game.

A failure is any of:

- a kernel panic (`*** KERNEL PANIC ***` or a trap dump);
- a hang that misses the final marker before the qtest timeout;
- the fuzzer being killed by a signal instead of exiting 0.

The seed is printed before the first call and in the final marker:

```
QTEST: sysfuzz seed=0x5eed123456789abc seconds=300
...
QTEST: sysfuzz ok seed=0x5eed123456789abc ops=... errors=...
```

Reproduce a run by booting the same image with `/etc/sysfuzz` containing
`<seconds> <seed>` or by running `bin/sysfuzz --seconds 300 --seed 0x...`.

The gate is `cargo xtask qtest --case sysfuzz`, which runs the fuzzer for five
minutes inside QEMU.
