# [M] Answer moq-archive holes identically on live and historical reads

## Goal

`moq-archive` returns the same gap verdict (`Skipped` vs `NotFound`) for missing groups whether a subscriber reads them during live replay or later from historical storage, eliminating the live-vs-historical divergence in `rs/moq-archive/src/consumer/track.rs`.

Non-goals: changing the stored format, which [archive-skip-ranges](/quest/0.22.x/archive-skip-ranges.md) owns.

## Plan

Split out of [moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178), tracked in [moq-dev/moq#10301](https://github.com/moq-dev/moq/issues/10301) (imported into `m3` 2026-12-02 as a shipped-code bug fix per the maintainer rule in [quest/README.md](/quest/README.md) that every open issue has a quest).

Today `Live::push` (`rs/moq-archive/src/consumer/track.rs`) calls `skip_groups(next..entry.sequence)` for holes during live replay, while `serve_stored` calls `drop_groups(gap..found.sequence)` (`NotFound`) for the exact same holes on historical fills because `rs/moq-archive/src/layout.rs` stores only entries and no skip runs.

Steps:
- Answer strictly from the skips [archive-skip-ranges](/quest/0.22.x/archive-skip-ranges.md) persists (maintainer, [moq-dev/moq#11006](https://github.com/moq-dev/moq/pull/11006#issuecomment-7501164358)): `Skipped` only for recorded skips, `NotFound` for every other hole, live and historical alike.
- Add integration tests verifying live replay and historical reads return identical gap verdicts for both skipped and missing runs across v2 and bumped-version archive objects.

Public API: none. Wire and stored format: none beyond archive-skip-ranges.

Decided 2026-12-08 (maintainer, /quest-run): strict only on v3 objects. v3 objects answer strictly; v2 objects keep today's answers (live `Skipped`, historical `NotFound`), so no existing recording regresses. Rejected: strict everywhere (regresses timed-track replays of every v2 archive); land with the v3 default flip.

## Required

- [archive-skip-ranges](/quest/0.22.x/archive-skip-ranges.md) - persists every upstream skip, which the strict answers replay

## Closes

- [#10301](https://github.com/moq-dev/moq/issues/10301)
