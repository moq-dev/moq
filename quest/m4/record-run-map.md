# [M] Extend a reader's reported runs in place

## Goal

A reader's `Record::reported` (`rs/moq-net/src/model/record.rs`) extends a coalesced run in place
when a report touches it, instead of `rangemap` removing that run and inserting the merged one,
so the per-group cost [moq-dev/moq#9579](https://github.com/moq-dev/moq/pull/9579)'s structural
coalescing added to `annexb-export-*` shrinks while every record stays as bounded and reports
exactly what it does today.

## Plan

Decided 2026-12-01 (maintainer, on [moq-dev/moq#10095](https://github.com/moq-dev/moq/pull/10095)):
✅ a run map that extends in place, differential-tested against `rangemap`, as its own quest
(rejected: accepting #9579's remaining cost; doing it in #10095 before landing).

Measured at `838b8cefe3` merged with #10095 (callgrind on `annexb-export-queued-groups/64/1`, per
export): `RangeMap<u64, Report>::insert` costs about 247k, against 152k before #9579. #9579 tells
each handed-out group to the copy's record too (`Subscriber::settle_if_dropping`), and
`rangemap::RangeMap::insert` extends a touching run with the same value by two range lookups, a
remove, and an insert, about four `BTreeMap` descents where an unmerged insert took one. The whole
#9579 step was +188k (3.747M base). Estimated, not measured: about half of it comes back.

- Replace `reported`'s `RangeMap<u64, Report>` with a map from run start to `(end, Report)` that
  extends the run ending at a report's start through `range_mut(..=start).next_back()`, and
  merges the following run only when the extension reaches it. Keep the API `record.rs` and
  `track.rs` use (`insert`, `remove`, `gaps`, `overlapping`, `get`, `get_key_value`,
  `contains_key`, `len`, `is_empty`, `last_range_value`, `iter`), or the subset they need, so the
  change stays inside the type. `pending` (`RangeMap<u64, Pending>`) may share it if it measures
  better.
- Verify with a property test that drives random insert/remove sequences through the new map and
  `rangemap`, and checks every query and the run count (which `Record` bills) agree.
- Re-measure `annexb-export-queued-groups/64/1` and `annexb-export-bytes/1tracks-64frames/4096`
  before and after on one pinned core, as the bench README's paired comparison does.

## Related

- [Nightly](/quest/0.22.0/ci/nightly/README.md) - the 11-30 paired regressions this came from
