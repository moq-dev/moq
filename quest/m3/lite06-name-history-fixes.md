# [M] Fix lite-05/06 name_history marking queued and narrowed-budget history Final (Rust and JS)

## Goal

`TrackRun::name_history` on `moq-lite-05/06` marks queued history drops as withdrawable until actually sent and never marks narrowed-budget cached history `Final`, so a later widening still serves cached groups and a double widening never loses groups depending on cache debt.

Non-goals: changing `moq-lite-05/06` wire formats or re-enabling legacy anchor emulation removed by `lite06-refuse-anchors`.

## Plan

Combines [moq-dev/moq#10215](https://github.com/moq-dev/moq/issues/10215) and [moq-dev/moq#10296](https://github.com/moq-dev/moq/issues/10296) item 1 (both caused by [moq-dev/moq#10037](https://github.com/moq-dev/moq/pull/10037) in `TrackRun::name_history`).

Two bugs share `TrackRun::name_history` (`rs/moq-net/src/lite/publisher.rs`, mirrored in `js/net/src/lite/publisher.ts` for item 1):
1. **Narrowed budget blocks widening (`#10296` item 1, Rust + JS):** on any budget change, `name_history` marks all untold keys in `vouched..placed` as `Report::Final`, causing a later widening to hit `record_mut().told(key)` and drop cached groups that should be served. Mark as final only what upstream verdicts or the track's Max Age prove can never be re-offered (never cache eviction or a temporary budget narrowing).
2. **Queued drops marked `Final` before send (`#10215`, Rust):** `name_history` records queued `self.history` drops as `Report::Final` before `buffer_hole` drains them, so `Record::fold` under cache debt absorbs them into `floor`/`delivered` and `untell` on a double widening before drain cannot restore `[placed2, placed1)`. Record queued history as `Report::Withdrawable` until `buffer_hole` sends it.

Steps:
- Fix both bugs in `rs/moq-net/src/lite/publisher.rs` and mirror the narrowed-budget fix in `js/net/src/lite/publisher.ts`.
- Add paused-clock regression tests for narrow-then-widen (Rust + JS) and double-widening under cache debt before `self.history` drains (Rust).

Public API: none. Wire: none.

## Closes

- [#10215](https://github.com/moq-dev/moq/issues/10215)
