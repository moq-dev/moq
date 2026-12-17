# [M] Fit Weekly paired rust-track benchmark inside its 55-minute budget

## Goal

Weekly's paired `rust-track` benchmark completes all cases and regression checks reliably within its 55-minute step budget.

## Plan

Imported 2026-12-15 (found by [moq-dev/moq#11819](https://github.com/moq-dev/moq/pull/11819)). Four consecutive Weekly runs (Dec 10–13) exhausted the 55-minute step with ~43 minutes left after builds, completing only 64 of 298 cases (`track_fill[1r/1024]` alone took 256 s).

- Profile setup and timed sampling separately for the large `track_fill` and fetch cases in `rs/moq-net/benches/track.rs`.
- Eliminate repeated out-of-timing setup work while keeping identical initial state and measured work for every case.
- If the complete paired run still exceeds the 55-minute step budget after setup cleanup, split `rust-track` across `swole` paired shards and merge their reports, validating that every expected case appears once and a missing shard fails the job.
- Coordinate any target split with [moq-dev/moq#11733](https://github.com/moq-dev/moq/pull/11733) (single-threaded track instruction counts, merged on `main`), and measure the complete `rust-track` group against the same base before and after, including build cost.

Public API: none. Wire: none.

## Closes

- [#12019](https://github.com/moq-dev/moq/issues/12019)
