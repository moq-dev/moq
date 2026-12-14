# [S] Judge publisher and miss views of a stale run from its settled suffix (Rust and JS)

## Goal

Every place that asks whether a received stale run settles a reader judges it as
the reader's drop scan does since
[moq-dev/moq#11601](https://github.com/moq-dev/moq/pull/11601): from the
run's start or the start of any later range inside it (`settled_from` /
`settledFrom`), clipped to that start, so the publisher and miss views of the
same keys agree with the reader's. Mirrored Rust/JS regression tests. No
public API or wire change.

## Plan

Still judging only the run's own clipped start with `settles`:

- `next_settled_drop` (`rs/moq-net/src/model/track/state.rs`) and JS
  `#nextSettledDrop` (`js/net/src/track.ts`), read by publisher callers such as
  `historyStart` (`js/net/src/lite/publisher.ts`) and `final_reach`.
- `Misses::unknown` (`rs/moq-net/src/model/track/miss.rs`) and JS `#unknownRuns`
  (`js/net/src/track.ts`).

Scenario: a lite-07 reader reads [0,3) and [10,∞), and the track holds a received
stale run [5,12) at the reader's budget. The drop scan reports [10,12);
`next_settled_drop(5..12)` returns `None`.
