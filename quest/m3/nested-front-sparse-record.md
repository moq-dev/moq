# [S] Stop nested fronts from growing one record entry per group over lite-05/06 sparse keys

## Goal

Nested relay fronts reading a `moq-lite-05/06` sparse-key track keep bounded `reported` record entries instead of growing one entry per group, verified by a nested-front steady-state test.

Non-goals: changing `moq-lite` wire formats or public `moq-net` APIs.

## Plan

Follow-up of [moq-dev/moq#10177](https://github.com/moq-dev/moq/pull/10177) (`lite06-sparse-skips`), tracked in [moq-dev/moq#10320](https://github.com/moq-dev/moq/issues/10320).

`Cursor::forget_past_budget` (`rs/moq-net/src/model/track.rs`) folds gaps past budget into `delivered.runs` while recording them in `delivered.unreported` (`rs/moq-net/src/model/delivered.rs`). `Reader::next_drop` (`rs/moq-net/src/model/resume.rs`) discards non-`Skip` drops (including lite-05/06 superseded `Old` drops) whenever `delivered.covers(run)` without consulting `delivered.unreported()`, so on nested fronts the inner arrival-order reader swallows them and the outer front never merges its `reported` record.

Steps:
- Forward `unreported` drops in `Reader::next_drop` (or fold/cap `reported` cleanly) so outer fronts merge gaps into bounded runs.
- Add a nested-front sparse-key test asserting bounded record entry count over many groups, and run `/verify-subscribe` if drop-forwarding invariants change.

Public API: none. Wire: none.

## Required

- [A steady sparse-key broadcast stops growing over moq-lite-06](/quest/m1/lite06-sparse-skips.md) - single-front lite-06 sparse-key record fix

## Closes

- [#10320](https://github.com/moq-dev/moq/issues/10320)
