# [S] Start the slowest tooling tests first

## Goal

`just gh test` starts its slowest tests immediately instead of leaving them at
the tail of an 8-worker queue.

## Plan

The Cargo lock stall in `bench/profile.test.py` and the serial `cargo nextest`
runs in `sh/rs/test-lints.test.py` left with
[those tests](https://github.com/moq-dev/moq/pull/13875). The slowest remaining
tests (`sh/dispatch-query.test.py`, `sh/rs/select.test.py`) still sit mid-list in
`sh/gh/test.txt`, behind the 8-worker `CHECK_TOOLING_JOBS` default in
`rs/xtask/src/jobs.rs`.

1. Move `sh/dispatch-query.test.py`, `sh/rs/select.test.py`, and
   `sh/api-diff/run.test.py` to the top of `sh/gh/test.txt`.
2. Scale the default `CHECK_TOOLING_JOBS` to `available_parallelism().min(16)`,
   keeping the override.
3. Measure `quest gate just gh test` before and after.

Public API: none. Wire: none.
