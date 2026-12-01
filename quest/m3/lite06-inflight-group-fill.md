# [S] Document and pin lite-06's fill for a group still in flight

## Goal

Over `moq-lite-06`, a copy whose cache holds nothing (`cache::Config::with_capacity(0)`)
reading a track with a `max_age` opens one fill subscription, for the first key gap,
that the live subscription's in-flight group answers. That fill stays. The code that
issues it says why it happens and why it is kept, and a moq-net test pins it: exactly
one extra subscription on lite-06 and none on later versions.

## Plan

Decided 2026-12-01 (maintainer, /quest-run): ✅ keep the lite-06 first-gap fill
subscription and document why (rejected: judge the gap as already accounted for;
bound the lite-06 Recovery range at the run's end). It costs one extra SUBSCRIBE per
affected reader, and metering is already correct after
[moq-dev/moq#10139](https://github.com/moq-dev/moq/pull/10139)
([decision](https://github.com/moq-dev/moq/pull/10143#issuecomment-7329043004)).

What happens, traced on `main` 2026-12-01 (keys are microseconds, groups 2 s apart):

- The reader takes group 0 (key 0), and the zero-capacity pool evicts it. Group 1
  (key 2 000 000) then arrives live, and the track's `lookup` holds only that key.
- `Misses::judge` (`rs/moq-net/src/model/track/miss.rs`) judges the keys
  `1..2000000` between the two groups a miss, and `Misses::promote` joins a fill for
  them. No drop covers that run.
- On lite-06, `RangeFills` sends the run on a `Recovery` subscription
  (`rs/moq-net/src/lite/subscriber/fills.rs`). `Recovery::new` leaves the range open
  before lite-07 (`!has_group_end()`), so the publisher answers with group 1, still in
  flight on the live subscription. The fill is satisfied without it and ends before
  any bytes are sent. Later gaps are not asked.

Work:

- Extend the comment at `Recovery::new`'s open-range choice with what follows from it:
  on lite-06 a fill for a gap below a group still in flight is answered by that group
  and ends empty, and that costs one SUBSCRIBE, which is kept over bounding the range.
- In `egress_stats::egress_counts_each_delivered_group_once_without_a_downstream_cache`
  (`rs/moq-net/tests/integration/egress_stats.rs`), assert the subscription
  count, `requests(&registry).1`: 2 on `moq-lite-06`, 1 on each later version the test
  runs (lite-07 and the moq-transport drafts). Update the test's doc comment to say the second subscription is expected and kept.
- The test runs on a controlled clock, but pinning exactly 2 still needs a reason the
  later gaps (after groups 1 to 3) open no fill. Find it in `Misses::judge` and name it
  in the test's doc comment. If the count turns out to depend on timing, stop and
  record that under `## Waiting` rather than loosening the assert.
- No protocol doc covers relay fills; add none.

Public API: none. Wire: none.

## Related

- [Sparse skips on lite-06](/quest/m1/lite06-sparse-skips.md) - how a lite-06 publisher reports the key runs between group starts
- [Preempted group fetch](/quest/m3/fetch-preempted-group.md) - also changes when a reader asks for a group again
