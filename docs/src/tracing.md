# Hoofprint tracing and flight recording

Hoofprint is CentaurOS's always-safe tracing facility. It is designed for the
places where a normal logger cannot run: the scheduler, interrupt dispatch, the
page-fault handler, the slab allocator, the ring submit path, the network and
disk drivers, and the panic path. Recording never allocates, never blocks, and
never takes a lock.

## Records

An event is exactly 32 bytes:

| field | size | meaning |
|---|---:|---|
| `tsc` | 8 | raw timestamp counter |
| `seq` | 4 | 1-based write sequence; `0` while the writer is mid-update |
| `cpu` | 2 | dense CPU index |
| `id` | 2 | compile-time event id |
| `a`, `b`, `c` | 12 | event arguments (32 bits each) |
| reserved | 4 | zero; keeps the record 32-byte aligned |

Each CPU owns a 1024-record overwrite ring (32 KiB). A writer increments its
per-CPU counter, fills the body with volatile stores, then publishes the
sequence. A reader copies the body, accepts it only if the sequence still
matches, and skips a record caught mid-write or overwritten. The last 1024
events per CPU are therefore best-effort, not a reliable queue.

The disabled cost is one relaxed atomic load and one predictable branch. The
`qtest-bench` measurement prints both the disabled and enabled cycles per call;
on the reference TCG run the disabled path is about ten cycles and a recorded
event is roughly two hundred, including `RDTSC` and the ring append.

## Event ids and names

The ids are constants in `crates/centaur-trace/src/events.rs`: context switch,
syscall enter/exit, IRQ, page fault, slab alloc/free, ring submit/complete,
network receive/transmit, disk read/write, trace on/off, panic, and the boot
splash start/end markers. The matching
names are emitted into a linker-preserved `.hoofprint` section. The kernel
exports the section bounds from `kernel/linker.ld`, so `trace_ctl` can enumerate
names without a runtime registry or an allocation.

Arguments are documented per event next to the constants. For example, a
context switch records the outgoing thread id, the incoming thread id, and the
incoming scheduling class; a disk event records the LBA, block count, and
device index.

## Instrumented points

- `sched::schedule`: outgoing/incoming thread and class.
- `syscall_dispatch`: syscall number and first two arguments, then the encoded
  result on exit.
- `trap_dispatch` and `page_fault`: vector/error/CS and CR2/error/RIP.
- `mm::heap`: slab alloc and free, including the size class and pointer.
- `ring::enter`: submission batch and completion batch.
- `net::transmit` and `net::poll`/`poll_wait`: frame length and EtherType.
- `virtio_blk` and `nvme`: LBA, block count, and device index.

## Userland control

`trace_acquire` gives PID 1 a `Trace` capability. `trace_ctl` requires
`Rights::TRACE` and takes a handle, an operation, a buffer, and a length:

| operation | meaning |
|---|---|
| `TRACE_OP_ON` | enable recording |
| `TRACE_OP_OFF` | disable recording |
| `TRACE_OP_CLEAR` | disable and discard every record |
| `TRACE_OP_INFO` | fill `TraceInfo` |
| `TRACE_OP_DUMP` | copy surviving records (`TraceEvent` array) |
| `TRACE_OP_NAMES` | copy the event-name table (`TraceName` array) |

The `trace` tool is the userland front-end:

```text
trace on
trace off
trace dump [--limit N]
trace dump --chrome [--limit N]
trace top [--limit N]
trace info
trace clear
```

`dump --chrome` writes a Chrome trace-event document. Open it in Perfetto or
`chrome://tracing`: every event is an instant event with `ph: "i"`, `s: "t"`,
`ts` in microseconds derived from the calibrated TSC, `pid` zero, `tid` the CPU,
and the three raw arguments in `args`. The encoder lives in `centaur-trace` and
has a strict host-side JSON-schema test; `cargo xtask qtest --case trace` also
validates the document that actually crossed the syscall boundary.

## Flight recorder

A panic adds a `panic` event and dumps the newest 64 records per CPU to serial
and the framebuffer without allocating or taking a lock. If the block device has
a tail outside the CentaurFS block range, the same text goes into a 16 KiB
preallocated buffer and is written directly to those reserved blocks. The
`crashlog` tool reads the record through the capability-gated `CrashRead`
syscall on the next boot. When no tail exists, the panic output is serial and
framebuffer only; the kernel never corrupts the filesystem to keep a diagnostic.

The `crash` qtest boots a CFS image with tracing on, panics, reboots the same
image, and asserts that `crashlog` prints the previous panic's message and last
Hoofprint events.

## Boot profiling

`cargo xtask qtest --case bootprofile` enables Hoofprint for the entire boot,
then prints the ten most frequent events before userland starts. A reference
boot (with the ordinary smoke workload) shows:

```text
BOOTPROFILE: id=4 name=irq count=381
BOOTPROFILE: id=6 name=slab_alloc count=261
BOOTPROFILE: id=7 name=slab_free count=260
BOOTPROFILE: id=1 name=context_switch count=105
BOOTPROFILE: id=2 name=syscall_enter count=4
BOOTPROFILE: id=3 name=syscall_exit count=4
BOOTPROFILE: id=8 name=ring_submit count=4
BOOTPROFILE: id=9 name=ring_complete count=4
BOOTPROFILE: id=5 name=page_fault count=1
```

The measurement that mattered was the 10 000-iteration allocator stress run on
every boot: it dominated `boot_to_init_ns` at about 10.75 s on TCG. Moving the
exhaustive run to the `qtest-stress`/`qtest-soak` gates and keeping a 1 000
iteration smoke run reduced that metric to about 1.74 s on the same
configuration. No other boot phase came close, so no further optimisation was
justified by the data.

## Boot-time cost

Hoofprint is disabled by default unless the kernel command line contains
`trace` (or `hoofprint`). The trace tool can enable it at runtime. Benchmark
runs measure the disabled branch directly; there is no hidden formatting,
allocation, or per-CPU bookkeeping when tracing is off.
