# [M] Keep producer group spans from overlapping

## Goal

`rs/moq-net`'s producers enforce the `moq-lite-07` draft's span rule ("Spans never overlap: no Group starts strictly inside a finished Group's span, and every frame of a lower Group is timestamped before every frame of a higher Group", and `GROUP_END`'s End is "no greater than the next Group's start"): a call that would break it is refused with `Error::TimestampMismatch`, like a rewound frame, and `src/model/spans_model.rs`'s span rules pass `kio::model::check` instead of being pinned as counterexamples.

Non-goals: wire changes (the draft already states the rule; only enforcement is missing); `js/net` until [rs2ts-js](/quest/m5/rs2ts-js.md) replaces it.

## Plan

Found by [group-spans](https://github.com/moq-dev/moq/pull/10075)'s `kio::model` check, which replays every history of up to four producer calls on a timed track through the real `track::Producer` and `group::Producer`. Today's shortest counterexamples, each within three calls (`spans_model::spans_overlap` pins them):

- `append_group(1)`, `finish_at(3)` on it, then `append_group(2)` (or `create_group(2)`): group 2 starts inside `[1, 3)`. `track::Neighbors::admit` compares only starts.
- `append_group(1)`, `append_group(2)`, then `finish_at(3)` on group 1: `group::Producer::check_end` checks only the group's own start and frames, not the next group's start.
- `append_group(1)`, `append_group(2)`, then `write_frame(2)` on group 1: only frame 0 is checked against neighbors (`GroupState::check_frame`), so a lower group keeps taking frames at or past a higher group's start.

Fix shape: the track's `bounds` map records the earliest start each bound group allows its successor, `max(finish_at end, latest frame + 1)` (an end equal to the last frame must still keep a successor off that frame's time, while adjacent spans stay valid), beside its start; `Neighbors` carries the floor's, `admit` refuses a start below it, and `check_frame` and `check_end` check every frame and the end against the ceiling, not only frame 0. Then flip `spans_overlap` to `model::check(Spans::new(4, true))` passing. This edits `src/model/track.rs`, which [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) ([moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961)) is rewriting, so it waits for that to land.

The model also opens whole groups as a lite session does for a received GROUP header from frame 0 (`track::Producer::create_group_at`, then frame 0, and a GROUP_END that skips the starts its span covers). That skip refuses a later group inside a received span, but a group that arrived first is kept (`Receive(1)`, `Receive(2)`, then group 1's GROUP_END at 3), and frames still pass a later start; every reachable history replays without a panic. Copies that start mid-group (`Frame Start > 0`, never checked against neighbors) are not modeled. The model does not cover the session's stream accounting around a refused group (drops, resets), which the per-range accounting child of [lite07-wire-invariants](/quest/m2/lite07-wire-invariants/README.md) owns.

## Waiting

- Maintainer: when a received group breaks the span rule, should the receiver refuse it like a local one or keep it as the peer sent it? Frame 0 of a received group is already checked against its neighbors (`group::Origin::Bound`), and the rule constrains only the publisher today.
  - Refuse it like a local group (Recommended) - one rule for every producer, so a relay serves only conforming spans downstream
  - Keep it as sent - a hostile peer's overlap reaches only its own broadcast already, and refusal adds a new failure on the receive path

## Required

- [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) - rewrites `track.rs`'s `Neighbors`, `bounds`, and `first_frame` this fix edits
