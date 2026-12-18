# [S] Keep groups returned via Cursor::give_back owed to ingest pacing

## Goal

A group returned via `Cursor::give_back` (`rs/moq-net/src/model/track/cursor.rs`) remains owed to ingest pacing (`Handle::owed()` / `poll_unowed`) until it is genuinely read or passed, handling multi-reader accounting cleanly so ingest cannot shed front frames before the group is handed out again, verified by a deterministic regression test.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12383](https://github.com/moq-dev/moq/issues/12383) (found during review of [moq-dev/moq#12267](https://github.com/moq-dev/moq/pull/12267), pre-existing on `main`).

Today `Cursor::give_back` returns an unread group from an unordered read so it can be handed out again, but leaves the group's `held` flag set. When a publisher waiting on stream credit gives back group `K` (e.g. a higher-ranked group takes its stream) and drops the consumer, `wanted` is false and `held` is true, so `poll_unowed` returns `Ready` and ingest pacing sheds `K`'s front frames before the cursor hands `K` out again (leaving the reader with `Lagged` or missing frames).

Guidance:

- Fix the `held` / `owed` accounting across `Cursor::give_back` (`rs/moq-net/src/model/track/cursor.rs`) and `Handle::owed()` / `poll_unowed` (`rs/moq-net/src/model/group.rs`) so a given-back group stays owed until genuinely consumed or passed.
- Handle multi-reader accounting cleanly (for example, when Reader A already read and left group `K` while Reader B took `K` and gave it back: decrementing a hand-out count or tracking per-reader/active-handout state rather than naively clobbering another reader's hold).
- Add a deterministic regression test reproducing premature front-frame shedding after `give_back` (both single-reader and multi-reader cases).

Public API: none. Wire: none.

## Closes

- [#12383](https://github.com/moq-dev/moq/issues/12383)
