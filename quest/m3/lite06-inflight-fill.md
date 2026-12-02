# [XS] Document and pin lite-06's empty fill for a group still in flight

## Goal

Over `moq-lite-06`, a reader with a zero-capacity cache opens one fill
subscription for the gap below a group still arriving live, and that fill ends
without sending bytes. The code says why, and a test pins the count, so a
change that adds or removes fills on any version fails loudly.

Not goals: capping the lite-06 recovery range, or any wire or API change.

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[#10147](https://github.com/moq-dev/moq/issues/10147)): ✅ keep the fill and
document it; it costs one extra SUBSCRIBE per affected reader (rejected:
treating the gap as already covered; capping the lite-06 `Recovery` range at
the gap's end, which still costs a round trip and could hang until the stall
timer fires).

Traced on `main` 2026-12-01: the reader takes group 0, the pool evicts it,
group 1 arrives live, and `Misses::judge` (`rs/moq-net/src/model/track/miss.rs`)
treats the keys between them as missing. `RangeFills` sends that run on a
`Recovery` subscription (`rs/moq-net/src/lite/subscriber/fills.rs`), and
`Recovery::new` leaves its range open before lite-07 (`!has_group_end()`), so
the publisher answers with group 1, already arriving live, and the fill ends
empty.

- Extend the comment on `Recovery::new`'s open range with this case and why
  the extra SUBSCRIBE is kept.
- In `egress_counts_each_delivered_group_once_without_a_downstream_cache`
  (`rs/moq-net/tests/integration/egress_stats.rs`), assert
  `requests(&registry).1`: 2 on lite-06, 1 on lite-07 and the moq-transport
  drafts.
- Pinning exactly 2 needs the reason later gaps open no fill: find it in
  `Misses::judge` and name it in the test's doc comment. If the count depends
  on timing, stop and report it rather than loosening the assert.

## Closes

- [#10147](https://github.com/moq-dev/moq/issues/10147) - lite-06: document and pin the empty fill for a group still in flight

## Related

- [Sparse-key lite-06 skips](/quest/m1/lite06-sparse-skips.md) - other lite-06 gap behavior
- [Fetch a reset group](/quest/m3/fetch-preempted-group.md) - another fill a live group's fate decides
