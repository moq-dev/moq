# [S] A finished archive replay settles when its newest group was dropped

## Goal

A completed `moq-archive` replay that ends a track cleanly, at its stored `End::Finish` or, for a track with no stored `end`, just past its newest stored group, settles its track (`track.closed()` resolves, and readers waiting for arrivals see the end) even when its newest stored group is dropped (frame 0 pruned by retention, or its first frame not at its key), while fills still serve the retained history below. Non-goals: changing the replay's gap verdicts (see [archive-hole-verdicts](/quest/m3/archive-hole-verdicts.md)).

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan in m3, scoped to the clean end. [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492) later deleted `abort_at` and the stored error end (maintainer, 2026-12-04): a track with no stored `end` now replays as a clean end one past its newest stored group (`Live::end`), so it hangs the same way and this quest covers it too.

Why it waits (checked on `main` at `8bb6965325`):
- On its first push, the consumer feeds only the newest sequence (`rs/moq-archive/src/consumer/mod.rs`, `refresh`).
- `Live::entry` (`rs/moq-archive/src/consumer/track.rs`) drops that group (`requests.drop_groups(seq..seq + 1)`) and creates none. So the producer's live edge stays at 0, while `Live::push` records `Reach::Closed(seq)`.
- `Live::end` skips only `seq + 1..fin` (nothing, for a track with no stored `end`). `0..seq` is neither produced nor dropped below the end, so `reaches` (`rs/moq-net/src/model/track.rs`) never holds.
- Ordered readers still end, through `final_key`. Readers waiting for arrivals end only on `is_complete`, so the lite publisher serving through `poll_recv_group` may never send the end either. Confirm this with a test.

Fix direction: account the keys below the feed's first sequence as history the replay has settled (as a relay copy's declared start does), rather than as owed by the live edge. Add tests for `End::Finish` and for a track with no stored `end`, plus one where an arrival reader sees the end.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492) merges, since it rewrites `Live::end`. Check the PR's state.

## Closes

- [#10481](https://github.com/moq-dev/moq/issues/10481)
