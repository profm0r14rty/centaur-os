# Shell reference

The interactive shell and the `cen` script runner are the same evaluator. A
pipeline moves typed values between builtins and external programs; when a
child emits structured frames the shell decodes them directly, and a raw child
keeps the tab-separated text fallback.

```text
centaur> ls | where size > 1kb | sort-by name
centaur> cat etc/hello.txt | grep hello
centaur> echo status is $?
```

## Syntax

| Form | Meaning |
| --- | --- |
| `a \| b` | pipeline; `b` receives `a`'s value |
| `a && b` | run `b` only when `a` succeeded |
| `a \|\| b` | run `b` only when `a` failed |
| `a ; b` | run both, regardless of status |
| `cmd &` | start `cmd` as a background job |
| `cmd > FILE` | write the final value to `FILE` |
| `cmd >> FILE` | append the final value |
| `cmd <<< TEXT` | feed `TEXT` to the first stage |
| `'text'` | literal; no `$` expansion |
| `"text $var"` | quoted with expansion |
| `*.dat` | unquoted glob, expanded by the shell |
| `$?`, `$NAME`, `${NAME}` | last status and variables |

Single quotes suppress `$` expansion; double quotes keep it. A word with no
quotes is also glob-expanded if it contains `*` or `?`. Expansion produces one
word per source word; there is no implicit word splitting.

`$?` is the status of the last command: `0` success, non-zero failure. A
command that is not found or whose program rejects its input sets a non-zero
status and reports a diagnostic on stderr without aborting the surrounding
list; that is what makes `;`, `&&`, and `||` useful.

## Builtins

| Builtin | Usage | Notes |
| --- | --- | --- |
| `cd` | `cd [DIR]` | default `/`; the shell holds the directory capability |
| `ls` | `ls [DIR]` | table with `name`, `type`, `size` |
| `where` | `where COLUMN OP VALUE` | `== != > < >= <=`; sizes/durations compare numerically |
| `sort-by` | `sort-by COLUMN [--desc]` | sort table rows |
| `select` | `select COL...` | project columns |
| `get` | `get COLUMN\|INDEX\|FIELD` | extract a column, list element, or record field |
| `each` | `each COLUMN` | turn a column into a list |
| `first` / `last` | `first`, `last` | first/last row or element |
| `length` | `length` | rows, elements, characters, or bytes |
| `echo` | `echo [WORDS...]` | with no words, passes the pipeline value through |
| `true` / `false` | `true`, `false` | set status `0` / `1` |
| `test` | `test EXPR` | `-e/-f/-d PATH`, `-z/-n STR`, `=`/`!=`, `-eq -ne -lt -le -gt -ge` |
| `let` | `let NAME = VALUE` | integer `+ - * / %`, or a joined string |
| `source` | `source FILE` | run a script in this shell |
| `env` | `env [NAME[=VALUE]]` | read the environment or a shell variable |
| `variables` | `variables` | table of shell variables |
| `jobs` | `jobs` | table of background jobs |
| `fg` | `fg [%ID]` | wait for a job |
| `bg` | `bg [%ID]` | restart a finished job in the background |
| `kill` | `kill %ID` | terminate a job through its process capabilities |
| `history` | `history` | command history |
| `help` | `help [NAME]` | builtins and host tools, or one command |
| `shutdown` | `shutdown` | power the machine off through PID 1 |
| `reboot` | `reboot` | reset the machine through PID 1 |
| `exit` | `exit [STATUS]` | leave the shell |

Examples:

```text
centaur> ls /etc | where size > 1kb | select name size
centaur> let total = 2 + 3
centaur> test $total -eq 5 && echo five
centaur> echo hello <<< ignored
centaur> ls | where size > 1kb > big.tsv
```

## Jobs and Ctrl-C

`cmd &` asks the host to run the line on its own kernel thread and records the
job id, line, and status. `jobs` refreshes the status, `fg` waits for a specific
job (or the most recent), and `bg` re-launches a finished job. `kill %N` calls
the host's `kill_job`, which terminates the process capability held for the
job's current foreground program.

Ctrl-C in the line editor calls `cancel_foreground`. In this revision the
interactive loop is blocked while a foreground child runs, so the key is
processed when the shell regains control; a terminal process-group signal is
future work. A script or non-interactive run can always `kill %N` a job.

## See also

- [Scripting guide](./scripting.md)
- [Pipe protocol](./pipe-protocol.md)
- [Utilities reference](./utilities.md)
