# [S] Keep js/room WatchingLiveAliases state exploration inside Bun's 5 s budget

## Goal

`js/room`'s `WatchingLiveAliases` state exploration (`js/room/src/flow.test.ts`) finishes well inside Bun's default 5 s test timeout under full-CI load while keeping all alias and reconnect invariants and leaving the default timeout unchanged.

## Plan

Imported 2026-12-20 from [#12659](https://github.com/moq-dev/moq/issues/12659). Ranked first in `test-flakes-6/` because it fails many PRs' CI (observed at 7552 ms against Bun's 5000 ms default under Apple Silicon `just ci`).

In `js/room/src/flow.test.ts`, `WatchingLiveAliases` explores `camera` (`camera`, `camera.hang`) and `screen` (`screen`, `screen.hang`) simultaneously in one BFS even though their `aliases`/`confirm` transitions and invariants are independent, squaring the explored state space and running `expect()` assertions on every transition.

Steps:
- Measure current state count, transition count, and runtime in `js/room/src/flow.test.ts`.
- Cut redundant exploration and per-transition overhead (for example, explore one kind's alias state machine exhaustively across reconnects with a separate lightweight check for `camera`/`screen` independence, and reduce per-step object/`expect` overhead in `check()`) while keeping every alias-retention, freshness, sync, and reconnect invariant intact.
- Keep Bun's default 5 s timeout unchanged and record before/after timings in PR validation.

Public API: none. Wire: none.

## Closes

- [#12659](https://github.com/moq-dev/moq/issues/12659)
