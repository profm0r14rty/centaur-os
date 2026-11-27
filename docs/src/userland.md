# The CentaurOS userland

This chapter is the user's guide: what you see after boot, how the shell works,
and what capabilities mean from the outside.

## What starts

PID 1 is `/bin/init`. On a normal image it:

1. runs the boot self-tests (IPC, rings, the async demo, the heap check);
2. applies `/etc/policy.toml` to the manifests in `/etc/manifests/`;
3. starts the log service (`/bin/logd`);
4. runs `/etc/utiltest.script` through the shell;
5. starts every service listed in `/etc/services`.

A service that exits non-zero is restarted with exponential backoff (50 ms,
100 ms, 200 ms) and then given up on. On the orderly power-off path init calls
`sync` and then `shutdown`; the `shutdown` utility does the same. The kernel
flushes CentaurFS and powers the machine off through ACPI.

## The prompt

The shell prompt is `centaur>`. It is a typed shell: every stage of a pipeline
passes a value, not a byte stream. The available types are integers, floats,
booleans, strings, paths, bytes, durations, sizes, lists, records, and tables.

```text
centaur> ls
+-----------+-------+-------+
| name      | type  | size  |
+-----------+-------+-------+
| big.log   | file  | 2.0kb |
| bin       | dir   | 0b    |
| etc       | dir   | 0b    |
| wide.dat  | file  | 4.0kb |
+-----------+-------+-------+
```

Sizes are numbers, so filters compare them numerically:

```text
centaur> ls | where size > 1kb | sort-by name
+----------+-------+-------+
| name     | type  | size  |
+----------+-------+-------+
| big.log  | file  | 2.0kb |
| wide.dat | file  | 4.0kb |
+----------+-------+-------+
```

`>` is a comparison operator inside `where` and a redirection everywhere else:

```text
centaur> ls | where size > 1kb > large.txt
centaur> ls | where size > 1kb | select name | get name
[big.log, wide.dat]
```

## Builtins

| Command | Meaning |
| --- | --- |
| `cd DIR` | Change directory (the shell holds the directory capability). |
| `ls [DIR]` | List a directory as a table. |
| `where COL OP VALUE` | Filter rows; operators `== != > < >= <=`. |
| `select COL...` | Project columns. |
| `sort-by COL [--desc]` | Sort rows numerically or lexically. |
| `get FIELD` | Extract a column, list index, or record field. |
| `each COL` | Turn a column into a list. |
| `first`, `last` | First or last row/element. |
| `length` | Count rows, elements, characters, or bytes. |
| `echo ...` | Pass text through (or forward the input value). |
| `help` | A table of builtins. |
| `history` | Previous command lines. |
| `env [NAME[=VALUE]]` | Read the process environment or shell variables. |
| `variables` | List shell variables. |
| `jobs`, `fg` | Background jobs (`cmd &`) and running the most recent one. |
| `exit [STATUS]` | Leave the shell. |

Tab completion covers command names and paths. The line editor supports
cursor movement, history (`Up`/`Down`), `Ctrl-A`/`Ctrl-E`, `Ctrl-K`/`Ctrl-U`/
`Ctrl-W` kill operations, `Ctrl-Y` yank, `Ctrl-C` cancel, and `Ctrl-D` EOF.

## Utilities

`ls`, `cat`, `echo`, `mkdir`, `rm`, `cp`, `mv`, `stat`, `ps`, `free`,
`uptime`, `uname`, `date`, `clear`, `hexdump`, `snapshot`, `shutdown`,
`reboot`, and a small full-screen editor `ed` live in `/bin`. `centaurfetch`
prints a system summary.

When output is piped, utilities emit tab-separated rows with a header. The
shell parses that back into a table, which is how `/bin/ls / | where size > 1kb`
stays typed even though `ls` is a separate process.

```text
centaur> /bin/ls / | where size > 1kb | sort-by name
centaur> stat etc/hello.txt
centaur> cat etc/hello.txt
centaur> centaurfetch
```

`ed FILE` reads the input capability and edits a file in place. `Ctrl-E` saves,
`Ctrl-C` quits (saving if modified).

## Capabilities from the user's point of view

There is no root user and no ambient authority. A program can only do what its
capability handles allow. Programs ask for capabilities in a manifest; the
policy file sets the maximum a role may hold. If a program asks for more than
policy allows:

- with `optional = false` the launcher refuses to start it and logs the denial;
- with `optional = true` it starts with the reduced set.

Concretely, an application that asks for `fs_read = ["/secret"]` is refused
when policy only allows `/etc` and `/bin`. One that asks for `/etc` and
`/secret` with `optional = true` starts with `/etc` only. Denials are reported
by init as `QTEST: policy refused ...` on the test image, and by the log
service on a normal boot.

The shell's own capabilities come from init: a log endpoint, the root
directory, and — for the interactive shell — the input device and a completion
signal. External programs receive only the log endpoint and the root directory.

## Log service

Every service writes formatted output to the endpoint in `CENTAUR_LOG`.
`/bin/logd` reads those messages and forwards them to the kernel console. The
same mechanism gives the shell a private output channel for each external
command, which is what makes structured pipelines possible.

## Shutting down

```text
centaur> shutdown
```

The utility calls `sync` and then the shutdown syscall. Only PID 1 may power
off or reboot. On a machine without ACPI S5 the kernel halts with a warning
instead.
