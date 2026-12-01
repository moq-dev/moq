# [M] A lite-06 reader asks no fill for a group its live subscription is delivering

## Goal

Over `moq-lite-06`, a copy whose cache holds nothing (`cache::Config::with_capacity(0)`)
reading a track with a `max_age` opens one upstream subscription per reader, not a
second fill subscription for a group its live subscription is still delivering. A
moq-net test fails on `main` by asserting no fill or second subscription opens for the
in-flight group, and passes after the fix. If the fill turns out to be needed, the PR
instead documents why in the code and the test pins the one request it makes.

## Plan

Found by [moq-dev/moq#10139](https://github.com/moq-dev/moq/pull/10139), which fixed
only how the wasted handoff is metered: a group now counts on its first delivered
frame. Its test,
`egress_stats::egress_counts_each_delivered_group_once_without_a_downstream_cache`,
reproduces the request.

What happens, traced on `main` 2026-12-01 with that test filtered to lite-06 (keys
are microseconds, groups 2 s apart):

- The reader takes group 0 (key 0), and the zero-capacity pool evicts it. Group 1
  (key 2 000 000) then arrives live, and the track's `lookup` holds only that key.
- `Misses::judge` (`rs/moq-net/src/model/track/miss.rs`) judges the keys
  `1..2000000` between the two groups a miss, and `Misses::promote` joins a fill for
  them (`FillState::join` in `model/track/fill.rs`). No drop covers that run.
- On lite-06, `RangeFills` sends each run on a `Recovery` subscription of its own
  (`rs/moq-net/src/lite/subscriber/fills.rs`). `Recovery::new` leaves the range
  open before lite-07 (`!has_group_end()`), so the publisher answers with the first
  group at or past key 1, which is group 1, still in flight on the live
  subscription. The fill is satisfied without it, and the subscription ends before
  any bytes are sent.
- Only that first gap is asked. The gaps after groups 1, 2 and 3 are not, so the
  first gap is judged differently from the rest.

Step one is finding why the later gaps are not misses (the arrival walk in
`Misses::judge_arrivals`, the reader's `taken` record, or the eviction inbox are
the likely places) and whether that reason also holds for the first gap. If it
does, the fix is to judge the first gap the same way: a gap between two groups the
live subscription delivered, with no `SUBSCRIBE_DROP` naming it, is accounted for,
since a lite-06 publisher names every run it skips as a drop
(`lite::Publisher::hole`, see [sparse skips](/quest/m1/lite06-sparse-skips.md)). If
the later gaps should have been asked too, so that a dropped group there would be
lost, the reasoning above is wrong. Stop and record that under `## Waiting`.

Tests, at the lowest layer that fails on `main`:

- A track-level test in `model/track.rs`'s tests with a zero-capacity pool and an
  ordered reader with a `max_age`. The reader takes group 0, group 1 arrives with a
  key gap, and `Requests::poll_requested_fill` stays pending. On `main` it yields a
  fill for the gap.
- Extend the #10139 integration test to assert `requests(&registry)` reports one
  subscription for every version. Today lite-06 reports two.

Run `just test interop --all`, since lite-06 is the version clients negotiate by
default.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10139](https://github.com/moq-dev/moq/pull/10139) is in the merge queue and adds the integration test this quest extends. Start once it merges (`gh pr view 10139 --repo moq-dev/moq --json state`).
- Maintainer: If the later gaps turn out to be skipped for a reason that also covers the first gap, how should lite-06 avoid the redundant fill for the in-flight group?
  - Judge the gap as accounted for (Recommended) - no fill and no request at all. It matches how the later gaps are already treated and rests on lite-06 naming every skipped run in a `SUBSCRIBE_DROP`.
  - Bound the lite-06 Recovery range at the run's end - keeps the round trip but stops the publisher handing over the in-flight group. `Recovery::new` leaves the range open because a lite-06 publisher may never answer a range no group starts, so this risks a fill that hangs until its stall timer fires.
  - Keep the fill and document why - costs one extra SUBSCRIBE per affected reader. Metering is already correct after #10139.

## Related

- [Sparse skips on lite-06](/quest/m1/lite06-sparse-skips.md) - how a lite-06 publisher reports the key runs between group starts
- [Preempted group fetch](/quest/m3/fetch-preempted-group.md) - also changes when a reader asks for a group again
