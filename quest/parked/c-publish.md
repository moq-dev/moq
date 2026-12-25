# [S] Published generated C runs the samples

## Goal

The generated moq-c release archive installs, and every doc/lib/c sample and
the C interop client build and run against it from a clean consumer checkout.
The smoke client (`test/smoke/clients/c`) checks the published generated
archive instead of the hand-written one.

## Plan

The generated C line proves the same cases with the built archive before
publication. This quest proves registry/release delivery after publication
and records the artifact versions and results.

Decided 2026-11-16 (maintainer, /quest-plan of the pre-cut audit, replacing
2026-10-25's "the hand-written `moq-c` ships at the next cut"): the
hand-written API ships at the cut as `libmoq` 0.22, its final line, and
`moq-c` stays
unpublished until this quest. So this is the first `moq-c` anyone can
install: it supersedes no published `moq-c`, and the published package it
replaces for C users is `libmoq`, whose source stays until
[c-retire](/quest/parked/c-retire.md). Its version is the shared minor
of the cut that ships it (`sh/version.py`).

The smoke client moves here rather than with
[C consumers](/quest/parked/c/consumers.md) because it checks a published archive,
and the generated one publishes only after that quest (decided 2026-10-31).
The move also takes the client from hand-written libmoq's `moq_origin_follow`
onto the generated `request`/`follow` (the other four smoke clients already migrated).

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - the breaking cut publishes the generated `moq-c` before this proves it from the registry
- [Generated C bindings](/quest/parked/c/README.md) - package and consumers pass before publication
