# [M] Keep producer group spans from overlapping

## Goal

`rs/moq-net`'s producers enforce the `moq-lite-07` draft's span rule ("Spans never overlap: no Group starts strictly inside a finished Group's span, and every frame of a lower Group is timestamped before every frame of a higher Group", and `GROUP_END`'s End is "no greater than the next Group's start"): a call that would break it is refused with `Error::TimestampMismatch`, like a rewound frame, and `src/model/spans_model.rs`'s span rules pass `kio::model::check` instead of being pinned as counterexamples.

Non-goals: wire changes (the draft already states the rule; only enforcement is missing); `js/net` until [rs2ts-js](/quest/m5/rs2ts-js.md) replaces it.

## Plan

Found by [group-spans](https://github.com/moq-dev/moq/pull/10075)'s `kio::model` check, which replays every history of up to three producer calls on a timed track through the real `track::Producer` and `group::Producer`. Today's shortest counterexamples (`spans_model::spans_overlap` pins them):

- `append_group(1)`, `finish_at(3)` on it, then `append_group(2)` (or `create_group(2)`): group 2 starts inside `[1, 3)`. `track::Neighbors::admit` compares only starts.
- `append_group(1)`, `append_group(2)`, then `finish_at(3)` on group 1: `group::Producer::check_end` checks only the group's own start and frames, not the next group's start.
- `append_group(1)`, `append_group(2)`, then `write_frame(2)` on group 1: only frame 0 is checked against neighbors (`GroupState::check_frame`), so a lower group keeps taking frames at or past a higher group's start.

Fix shape: the track's `bounds` map records each bound group's span end (its `finish_at` end, else its latest frame) beside its start; `Neighbors` carries the floor's end, `admit` refuses a start below it, and `check_frame` and `check_end` check every frame and the end against the ceiling, not only frame 0. Then flip `spans_overlap` to `model::check(Spans::new(4, true))` passing. This edits `src/model/track.rs`, which [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) ([moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961)) is rewriting, so it waits for that to land.

Received groups are `group::Origin::Unchecked` and bound nothing, so a hostile peer's overlapping spans reach only that broadcast; the model already covers that overlapping spans cause no panic on the same producer entry points the session ingest calls.

## Required

- [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) - rewrites `track.rs`'s `Neighbors`, `bounds`, and `first_frame` this fix edits
