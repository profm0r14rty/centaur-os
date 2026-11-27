## Summary

What does this change do, and why?

## Gate

Paste the real output of the gate you ran:

```text
$ cargo xtask check
$ cargo xtask qtest
```

## Checklist

- [ ] `cargo xtask check` passes.
- [ ] `cargo xtask qtest` passes.
- [ ] No new dependencies outside the allowed set.
- [ ] New `unsafe` blocks carry `// SAFETY:` comments.
- [ ] Docs/changelog updated where behaviour changed.
