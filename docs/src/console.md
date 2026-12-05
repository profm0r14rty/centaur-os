# Early console and logging

Phase 1 gives the kernel a console before interrupts, allocation, or a
scheduler exist. Output is available on two sinks at once: the 16550 serial
port and, when the firmware provides a usable linear framebuffer, a text
console rendered with an embedded PSF font.

## Serial

`kernel/src/serial.rs` drives COM1 at 115200 8N1. Initialisation disables UART
interrupts, programs the divisor through the DLAB latch, enables and clears
both FIFOs, and asserts DTR/RTS/OUT2. Writes poll the line-status register's
THRE bit before touching the transmit register. Reads check the data-ready bit
and provide both a non-blocking `try_read_byte` and a blocking `read_byte`.

Serial is the first sink brought up and the fallback when the framebuffer is
rejected or its lock is busy during a panic.

## Framebuffer

`kernel/src/fb.rs` consumes Limine's framebuffer response and refuses to use a
mode that is not 32 bits per pixel. It also validates:

- the pitch is at least `width * 4` and pixel-aligned,
- the base address is non-null and 4-byte aligned,
- every RGB mask has a non-zero size of at most eight bits and its shift keeps
  it inside a 32-bit word.

The driver never assumes a BGR layout. Each 8-bit palette channel is scaled to
the reported mask size and shifted by the reported shift, so the same palette
works on any channel order the firmware describes.

The console keeps a cursor by saving the pixels under the cell and restoring
them when the cursor moves. On scroll it moves the visible pixel data with one
overlapping `ptr::copy` and repaints only the newly exposed rows; it does not
redraw the whole screen pixel by pixel.

## Sink selection and photo mode

`console=serial`, `console=fb`, and `console=both` choose which sinks receive
output. `fb-log` keeps the glyph layout but renders at 2x scale with a forced
white-on-black palette, so a photograph of the screen stays legible. Scrolling
and the cursor use the scaled cell size; the cursor save buffer is sized for the
largest supported cell. See [Boot options](./boot-options.md).

## Font

`assets/font.psf` is a Terminus PSF1 font embedded with `include_bytes!`.
`crates/centaur-font` parses both PSF1 and PSF2, validates every offset, and
precomputes the ASCII code-point-to-glyph table. Parsing is host-tested against
synthetic PSF1/PSF2 files and against the real embedded font.

## ANSI subset

`crates/centaur-term` parses the SGR subset used by the logger:

- `0` reset,
- `1` bold and `22` normal intensity,
- `30`–`37` and `90`–`97` foreground colours,
- `40`–`47` and `100`–`107` background colours,
- `39`/`49` default foreground/background.

Bold selects the bright half of the 16-colour palette. Unknown SGR values and
other CSI sequences are consumed and ignored rather than printed.

## Logging

`crates/centaur-log` owns the level enum, the runtime filter, record formatting,
and the `error!`/`warn!`/`info!`/`debug!`/`trace!` macros. The kernel registers
a sink that adds the timestamp and writes through the console multiplexer.

The default filter is `Info`. A record looks like:

```text
[    0.000123] INFO  mm: HHDM offset: 0xffff800000000000
```

The timestamp is a Phase 1 stub that returns zero microseconds. Phase 2
replaces it with a TSC-derived monotonic clock. The field layout is already
fixed: seconds right-aligned to five columns, a dot, six fractional digits,
the level padded to five columns, the target, a colon, and the message.

Each record is wrapped in the level's ANSI colour (`ERROR` red, `WARN` yellow,
`INFO` green, `DEBUG` cyan, `TRACE` magenta), so serial terminals and the
framebuffer both show coloured output.

`kprint!` and `kprintln!` bypass the level filter and write directly to the
multiplexer; they are used for machine-readable markers such as
`QTEST: boot ok`.

## Kernel log ring and the splash

The logger formats each record once into a fixed stack buffer. It copies the
record into a bounded kernel ring (64 records, 224 bytes each) before handing it
to the console. While the boot splash owns the framebuffer, the console skips
only its framebuffer draw; serial and the ring still receive every record. A
record longer than 224 bytes is truncated with `...`.

The `logcat` utility reads the ring through `INFO_LOG_RING` and prints it, so
records hidden by the splash (or any earlier line that scrolled away) are still
available:

```text
centaur> logcat
logcat: kernel log ring
[    0.000000] INFO  boot: CentaurOS / Chiron kernel booting
...
```

The ring is not the userland `logd` channel. `logd` forwards a channel of
service messages; the ring is kernel-owned and exists before userland starts.

## Panic diagnostics

`kernel/src/panic.rs` prints a red banner, the panic message, file/line/column,
the CPU id, and a frame-pointer backtrace. Every frame pointer must be 8-byte
aligned, at or above the panicking stack pointer, and leave room for the saved
RBP and return address below the stack top captured at entry. A second panic
while the first is printing halts immediately instead of recursing.

After printing, the handler disables interrupts and halts. A qtest build (which
enables `qtest`) also writes `0x11` to the QEMU `isa-debug-exit` port; a product
panic never touches the test port. `cargo xtask symbolize <addr>...` resolves the
raw return addresses with `llvm-symbolizer` or `addr2line`. Because a saved
return address points just after the call instruction, `symbolize` subtracts
one byte before looking it up; pass `--exact` for literal addresses.
