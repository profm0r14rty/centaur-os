# ADR 0022: typed shell pipelines

> Partially superseded by [ADR 0038](./0038-pipe-objects-and-stream-negotiation.md):
> external output is captured through a pipe with a binary value framing, and
> the tab-separated fallback remains only for text-only children.

## Context

The flagship UX is a shell where `ls | where size > 1kb | sort-by name` works
and external utilities participate in the same pipeline. A byte-stream shell
cannot compare a rendered size without parsing it back, and it cannot give a
clear error when a stage receives the wrong type.

## Decision

Pipelines pass a `Value` (int, float, bool, string, path, bytes, duration,
size, list, record, table). Builtins operate on values directly. External
programs emit tab-separated rows with a header when `CENTAUR_STRUCTURED=1`; the
shell parses that into a table, using the header names so the `size` column
becomes a numeric `Size`. Rendering is ASCII tables on a terminal and TSV when
redirected.

`>` is ambiguous between redirection and the `where` comparison operator. The
parser disambiguates by command name: inside `where`, the first `>` is the
operator and a later `>` is a redirection.

External programs are spawned with a private log endpoint. The shell reads that
channel until the child exits, which is how it captures stdout without a kernel
pipe object. Children are not waited for end-of-stream alone: a zombie keeps its
handles until reaped, so the shell polls the process table and drains once more
before calling `wait`.

## Consequences

- The shell core is pure and host-tested; the userland host is the only part
  that touches capabilities.
- A child's structured output is trusted to have a consistent column count.
  Malformed rows are padded with empty cells.
- Pipelines that feed an external program do not yet pass their input value to
  it. The host ignores `input`; a future version can serialize it to a channel
  or a temporary file.
- `where` cannot use a redirection after the comparison in the same command.
  Write the redirect on a later stage, or use `-` conventions in a future
  revision.
