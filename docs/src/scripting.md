# Scripting guide

`cen FILE` runs a script; `cen -c 'COMMAND'` runs one line. Scripts use the
same lexer, pipeline evaluator, and builtins as the interactive shell.

```text
centaur> cen etc/utiltest.script
```

## Statements

A script is a sequence of statements separated by newlines or `;`.

```text
let n = 0
if test $n -eq 0 {
  echo zero
} else {
  echo other
}
for name in a b c {
  echo $name
}
while test $n -lt 3 {
  let n = $n + 1
}
def greet(who) {
  echo hello $who
}
greet world
source etc/lib.cen
```

- `let NAME = EXPR` evaluates `EXPR` after expansion. A single token is parsed
  as a literal (int, bool, size, duration, float, string). Three tokens with
  `+ - * / %` and integer operands produce an integer; anything else is joined
  with spaces into a string.
- `if CONDITION { ... } else { ... }` runs the condition as a command list and
  branches on its status. Use `test` for comparisons; `test` is a builtin so a
  `>` inside it is unambiguous.
- `for NAME in VALUES { ... }` expands each value (including globs) and binds
  `NAME` for the body.
- `while CONDITION { ... }` repeats while the condition status is zero. The
  evaluator refuses to exceed 100 000 iterations so a runaway script cannot
  hang the machine.
- `def NAME(PARAMS) { ... }` defines a function. Parameters are local
  variables; the previous values are restored on return. Calls may nest up to
  64 deep.
- `source FILE` reads a file and executes it in the same shell, so definitions
  and variables persist.

## Values and status

A command list's value is the last pipeline's value; its status is the last
command's status. `$?` expands to that status. Inside a script, a failing
command does not abort the script unless the next statement is guarded by
`&&` or a condition uses it.

```text
grep error log.txt
if test $? -eq 0 {
  echo found
}
```

## Testing scripts

`etc/utiltest.script` is the end-to-end regression for the utilities. Lines
that start with `expect TEXT` are a test-only directive: they compare the last
rendered value and abort the run with a non-zero status on a mismatch. The
shell buffers ordinary lines and parses them as a script, so multi-line blocks
work between `expect` checks.

```text
echo hello | grep hello
expect hello
```

## Limits

- Function call depth: 64.
- `while` iterations: 100 000.
- Output captured from one external command: 4 MiB raw; structured values are
  decoded incrementally.
- A pipe carries at most 64 KiB in the kernel ring; larger frames stream
  through it.
