# ADR 0021: manifests, policy, and attenuation

## Context

Capabilities are handles, but a launching environment still needs a policy
language: applications must be able to say what they need, and the system owner
must be able to say what any application may have.

## Decision

- Applications carry a flat TOML-subset manifest: name, version, role,
  optional flag, read/write path prefixes, net/spawn/trace booleans, args.
- `/etc/policy.toml` has defaults and `[role.<name>]` rules.
- The launcher computes `granted = requested AND policy` and either grants,
  refuses (logging every denial), or starts an `optional` app with the reduced
  set.
- Path prefixes are component aware. `/etc` allows `/etc/x`, not `/etcetera`.

The parser is `forbid(unsafe_code)`, has unit and property tests, and a
libFuzzer target.

## Consequences

- There is no per-path capability object yet, so the kernel cannot enforce
  "this program may read `/etc` but not `/secret`" on every `open`. Init
  attenuates the root handle to READ or READ|WRITE and refuses over-requests at
  launch. The manifest format already carries the finer-grained request, so
  adding path-scoped capabilities later does not change application metadata.
- `optional` is the explicit escape hatch that turns a policy mismatch into a
  reduced launch instead of an outage.
- The parser is intentionally stricter than TOML. Unknown keys, tables in
  manifests, and multi-line values are errors, which makes typos visible.
