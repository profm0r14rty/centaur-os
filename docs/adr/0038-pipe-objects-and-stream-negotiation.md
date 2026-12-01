# ADR 0038: pipe objects and stream negotiation

## Status

Accepted.

## Date

2026-12-01.

## Context

ADR 0022 gave pipelines typed values by flattening them to tab-separated text
and parsing them back in the shell. A child's output was captured over a
private channel endpoint, polled until the child became a zombie. That has
three limits: messages are 4 KiB datagrams, there is no stdin at all, and every
type distinction (size, duration, nesting) is lost across a process boundary.

R6 needs real pipelines: `ls | where size > 1kb | sort-by name | wc`, external
programs in the middle of a pipeline, and utilities that emit structured data
when piped. A text-only tool must still work in the same pipeline.

## Decision

### Pipes are kernel objects

`pipe_create` returns two capability ends over one 64 KiB byte ring. The read
end carries `READ|DUP|TRANSFER`; the write end carries `WRITE|DUP|TRANSFER`.
There is no separate `pipe_read`/`pipe_write`: the existing `read`/`write`
syscalls dispatch on the object kind, and their fourth argument is reserved as
`flags` (zero in R6.1) so a non-blocking mode can be added without another ABI
change.

Reads return one available chunk (at most 4 KiB) and commit the pop only after
the user copy succeeds. Writes block while the ring is full and return the
number of bytes already accepted if a signal or peer close arrives after
progress. Neither direction holds a spinlock across `block_current`; an
interrupted waiter re-wakes a peer so the only wake token is not lost.

### A zombie closes its pipe ends

Handles are released when a process is reaped. If a pipe write end lived that
long, a parent blocked in `pipe_read` would wait for EOF while the child waited
to be reaped: a deadlock. Pipe ends are therefore drained from the handle table
when the last thread retires, before the process is marked a zombie. Other
object kinds keep their current reap-time lifetime; closing sockets, files, and
VMOs at exit is a separate change.

### The first byte negotiates raw or structured

| byte | meaning |
| ---- | ------- |
| 0x00 | raw bytes |
| 0x01 | typed frames |

A raw producer's consumers skip one byte and read the rest verbatim, so
`cat`-style tools keep working. Mixing raw and structured writes on one pipe is
`EPROTO`; the first write decides.

Frames are little-endian and length-prefixed (`u32` length, at most 1 MiB).
The encoding is owned by `centaur-wire`, a `no_std`, `forbid(unsafe_code)`
crate with host tests and a libFuzzer target. Decoding enforces a node budget
(65 536 values), a depth limit (32), item/column/text limits, exact frame
consumption, and incremental fallible allocation. It never panics on untrusted
bytes.

### Values live in `centaur-value`

`Value` and `Table` moved out of `centaur-shell-core` into `centaur-value`, so
`centaurlib` and every utility can emit values without linking the shell
evaluator. `centaur-shell-core` re-exports the old path.

### stdio is an environment convention, not an ABI struct

Spawn copies capability handles into the child and advertises pipe ends as
`CENTAUR_STDIN`, `CENTAUR_STDOUT`, and `CENTAUR_STDERR` capability indices. The
alternative — three new fields in the `repr(C)` `SpawnInfo` — would force every
caller to rebuild and still needs an environment variable for the fallback
case. `centaurlib::proc::spawn_with_stdio` centralises the index arithmetic and
validates each end's rights.

`centaurlib` exposes process-global `stdin()`, `stdout()`, `emit`, and
`read_values`, plus handle-bound `StreamReader`/`StreamWriter` for a pipe the
caller created. stdout negotiates on first write; stderr is always raw and is a
separate sink, so an error or panic cannot corrupt a structured stdout stream.

## Consequences

- The shell captures external output with a blocking read to EOF instead of a
  poll loop, and returns a decoded `Value` for structured children.
- A structured child that calls `println!` after `emit` gets `EPROTO` before
  any bytes are written. A program that writes to its stdout handle with the
  raw `write` syscall bypasses negotiation and must emit the mode byte itself;
  `centaurlib` is the supported producer API.
- Frames can be larger than the ring; they stream across several chunks and
  are reassembled by the reader. The ring size is a throughput choice, not a
  correctness limit.
- There is no select/wait-many over pipes yet. Pipelines that read two streams
  concurrently use threads or avoid the situation; `wait_many` still accepts
  only signals, channels, and rings.
- stderr is separate but the shell does not yet capture it into a pipeline
  stage; `2>` belongs to R6.2. The plumbing exists.
- Every pipe end is a capability, so a job in R6.2 can hold a set of processes
  and their stream ends without ambient file descriptors.
