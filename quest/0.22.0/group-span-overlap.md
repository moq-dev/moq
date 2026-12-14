# [M] Keep producer group spans from overlapping

## Goal

`rs/moq-net` and `js/net` (`@moq/net`) producers enforce the `moq-lite-07` draft's span rule ("Spans never overlap: no Group starts strictly inside a finished Group's span, and every frame of a lower Group is timestamped before every frame of a higher Group", and `GROUP_END`'s End is "no greater than the next Group's start"): a call that would break it is refused with `Error::TimestampMismatch` (and matching JS error), like a rewound frame, a lite session refuses a received group that breaks it the same way, so a relay serves only conforming spans downstream, and `src/model/spans_model.rs`'s span rules pass `kla::Checker::check` instead of being pinned as counterexamples.

Non-goals: wire changes (the draft already states the rule; only enforcement is missing).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ mirror the span rule in `js/net` (`@moq/net`) in the same PR per `AGENTS.md` Cross-Package Sync (rejected: skipping `js/net` until [rs2ts-js](/quest/parked/rs2ts-js.md) replaces it).

Decided 2026-12-01 (maintainer, /quest-run, [moq-dev/moq#10075](https://github.com/moq-dev/moq/pull/10075#issuecomment-7300436831)): ✅ a receiver refuses a peer's group that breaks the span rule, as a local producer does, so a relay serves only conforming spans downstream (rejected: keep it as the peer sent it).

Found by [group-spans](https://github.com/moq-dev/moq/pull/10075)'s `kio::model` check, which replays every history of up to four producer calls on a timed track through the real `track::Producer` and `group::Producer`. Today's shortest counterexamples, each within three calls (`spans_model::spans_overlap` pins them):

- `append_group(1)`, `finish_at(3)` on it, then `append_group(2)` (or `create_group(2)`): group 2 starts inside `[1, 3)`. `track::Neighbors::admit` compares only starts.
- `append_group(1)`, `append_group(2)`, then `finish_at(3)` on group 1: `group::Producer::check_end` checks only the group's own start and frames, not the next group's start.
- `append_group(1)`, `append_group(2)`, then `write_frame(2)` on group 1: only frame 0 is checked against neighbors (`GroupState::check_frame`), so a lower group keeps taking frames at or past a higher group's start.

Fix shape: the track's `bounds` map records the earliest start each bound group allows its successor, `max(finish_at end, latest frame + 1)` (an end equal to the last frame must still keep a successor off that frame's time, while adjacent spans stay valid), beside its start; `Neighbors` carries the floor's, `admit` refuses a start below it, and `check_frame` and `check_end` check every frame and the end against the ceiling, not only frame 0. Then flip `spans_overlap` to `model::check(Spans::new(4, true))` passing. This edits `src/model/track.rs`, which moq-net-publisher-accounting ([moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961)) rewrote.

The model also opens whole groups as a lite session does for a received GROUP header from frame 0 (`track::Producer::create_group_at`, then frame 0, and a GROUP_END that skips the starts its span covers). That skip refuses a later group inside a received span, but a group that arrived first is kept (`Receive(1)`, `Receive(2)`, then group 1's GROUP_END at 3), and frames still pass a later start; every reachable history replays without a panic. That is today's behavior; after the fix the receive path follows the same rule as local producers: in the `Receive(1)`, `Receive(2)`, GROUP_END-at-3 case the GROUP_END is refused, since it is the call that breaks the rule (as `check_end` refuses a local `finish_at(3)` past group 2's start), and a frame past a later group's start is refused like a local write. Copies that start mid-group (`Frame Start > 0`, never checked against neighbors) are not modeled. The model does not cover the session's stream accounting around a refused group (drops, resets), which the per-range accounting child of lite07-wire-invariants (finished in [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446)) owns.
