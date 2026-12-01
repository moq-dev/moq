# [S] A reader joining a fill keeps its frame offset

## Goal

A reader that fetches a group from a later frame, and joins a history fill
that already covers that group from an earlier group, gets the same answer as
the same fetch run alone. Today `FillState::join`
(`rs/moq-net/src/model/track/fill.rs`) honors the reader's starting frame only
when its group is the fill's first group; for any later group it records the
join without the offset, so the fill asks the source for that group from frame
0. On a track whose publisher still holds only that group's later frames, the
joined fetch fails although the standalone one succeeds, so delivery depends on
which fills happen to be in flight.

## Plan

Decided 2026-12-01 (maintainer, /quest-run on
[moq-dev/moq#10066](https://github.com/moq-dev/moq/pull/10066)): ✅ an `m2`
quest that blocks the `0.22.0` cut, planned on its own so it can start before
[moq-dev/moq#9969](https://github.com/moq-dev/moq/pull/9969) lands (rejected:
`m3` after the cut).

- Reproduce with a model test: a fill covering groups `0..3`, then a reader
  fetching group 1 from frame 2 against a source that holds only frames 2+ of
  group 1.
- Recommended fix: a reader whose frame bounds for a group are narrower than
  what the fill would ask its source gets its own fill for that group, and
  that fill keeps its frame bounds through every later join while queued: a
  reader wanting more of the group (such as the whole group) never widens it,
  but joins or queues a fill of its own. Today's first-group branch widens a
  queued fill's start frame for a later reader, so the fix must not copy it.
  Also cover the reverse order: the whole-group reader first, then the suffix
  reader.
- Found by review of [moq-dev/moq#10066](https://github.com/moq-dev/moq/pull/10066).
  The join's frame handling predates
  [moq-dev/moq#10030](https://github.com/moq-dev/moq/pull/10030), which added
  the bookkeeping for groups asked alone.

Public API: none. Wire: none.
