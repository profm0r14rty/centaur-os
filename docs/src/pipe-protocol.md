# Pipe protocol

This chapter is the normative description of the byte stream that connects two
pipeline stages. The kernel pipe object, lifecycle, and design rationale are in
[ADR-0038](./../adr/0038-pipe-objects-and-stream-negotiation.md); the
capability API is in [IPC](./ipc.md#pipes-and-structured-streams).

## Negotiation

The first byte of a stream selects how the rest is interpreted:

| Byte | Mode |
| --- | --- |
| `0x00` | raw: the rest is uninterpreted bytes |
| `0x01` | structured: a sequence of value frames |

Any other byte is `EPROTO`. A writer latches the mode on its first output
operation. A raw consumer strips the mode byte and reads the rest verbatim, so
a text-only tool keeps working in a typed pipeline.

`centaurlib` implements the producer side (`stdout()`, `emit`) and the consumer
side (`stdin()`, `read_values`). A program that writes the raw `write` syscall
to a pipe end must emit the mode byte itself.

## Frame layout

All integers are little-endian.

```
frame   := u32(payload_len) || payload
payload := tag || body
```

| Tag | Type | Body |
| --- | --- | --- |
| `0x01` | Int | `i64` |
| `0x02` | Float | `f64` bits |
| `0x03` | Bool | one byte, `0` or `1` |
| `0x04` | String | `u32(len) || UTF-8` |
| `0x05` | Path | `u32(len) || UTF-8` |
| `0x06` | Bytes | `u32(len) || bytes` |
| `0x07` | Duration | `u64` nanoseconds |
| `0x08` | Size | `u64` bytes |
| `0x09` | List | `u32(count) || payload*` |
| `0x0A` | Record | `u32(count) || (u32(name_len) || name || payload)*` |
| `0x0B` | Table | `u32(cols) || (name)* || u32(rows) || (payload^cols)*` |

A table row must contain exactly `cols` cells. The encoder rejects a ragged
table instead of inventing cells; the decoder rejects one on the wire.

## Limits

| Limit | Value |
| --- | --- |
| payload per frame | 1 MiB |
| nesting depth | 32 |
| list/record items or table rows | 65 536 |
| table columns | 1 024 |
| string, path, or field name | 64 KiB |
| decoded values per frame | 65 536 |

Decoding never trusts a declared count for allocation: it checks the budget,
reserves incrementally with a fallible allocator call, and rejects a node bomb
before it can expand. A frame cut short by the writer is an error; a clean end
between frames is end-of-stream.

## Stream behaviour

- A read returns one available chunk (at most 4 KiB), not a full buffer, and
  `0` at end-of-stream.
- A write blocks while the 64 KiB ring is full. If the last read end closes,
  it returns `EPIPE`; once some bytes have been accepted it returns that count
  instead, so a retried frame write cannot duplicate data.
- Pipe ends are capabilities. A child receives them as `CENTAUR_STDIN`,
  `CENTAUR_STDOUT`, and `CENTAUR_STDERR` capability indices. Spawn copies the
  handles, so the parent drops its own copy to let the reader see EOF.
- stderr is always raw and is a separate stream; a panic therefore cannot
  corrupt a structured stdout frame sequence.

## Producer and consumer API

```text
stdout().write(bytes)      -> raw mode + bytes
stdout().emit(value)       -> structured mode + frame
stdin().read(buf)          -> raw bytes (EPROTO on structured)
stdin().read_values()      -> decoded values (EPROTO on raw)
StreamReader::new(handle)  -> read a pipe end you created
StreamWriter::new(handle)  -> write a pipe end you created
```

Mixing raw and structured writes on one stream is `EPROTO`; the mismatched call
fails before writing anything.
