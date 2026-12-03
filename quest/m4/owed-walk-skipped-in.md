# [S] Stop rebuilding skipped_in on every step of lowered-start owed walks (Rust and JS)

## Goal

`Reader::next_settled_drop` -> `Reader::let_go` (`rs/moq-net/src/model/resume.rs`) and its `@moq/net` counterpart (`js/net/src/resume.ts`) avoid O(S^2) `skipped_in` rebuilds during lowered-start owed walks while a capped copy is open, verified with a before/after handover benchmark.

Non-goals: changing `moq-lite` wire formats or public APIs.

## Plan

Found in `#10037` review, tracked in [moq-dev/moq#10275](https://github.com/moq-dev/moq/issues/10275).

`TrackRun::name_owed` (`rs/moq-net/src/lite/publisher.rs`) calls `next_settled_drop` per step, which calls `Reader::let_go`, eagerly rebuilding `self.skipped_in(self.groups.0..end, waiter)` whenever any capped copy is open (mirrored in `js/net/src/resume.ts` `#letGo` -> `#retains` -> `skippedIn`).

Steps:
- Compute `skipped_in` lazily in `Copy::retains` (or hoist/cache across `name_owed` steps) in both Rust and JS while preserving `let_go`'s skip transfer to `route.skips`.
- Measure before/after on a handover with ~20k skips in Rust and JS and confirm linear scaling.

Public API: none. Wire: none.

## Closes

- [#10275](https://github.com/moq-dev/moq/issues/10275)
