# 1. Record architecture decisions

- Status: accepted
- Date: 2026-11-27

## Context

CentaurOS is a long-lived, from-scratch operating system. Decisions about
toolchains, bootloaders, targets, and dependency policy have lasting
consequences and are easy to forget or misremember months later.

## Decision

We will record architecture decisions as Architecture Decision Records (ADRs),
one per file under `docs/adr/`, numbered sequentially and named
`NNNN-title.md`. Each ADR uses this template: Status, Date, Context, Decision,
Consequences. A decision is "accepted" once reviewed; superseded decisions are
marked accordingly rather than deleted.

## Consequences

- Rationale for past decisions is preserved and greppable.
- New contributors can understand why the project looks the way it does.
- Changes of mind are captured explicitly by superseding ADRs.
