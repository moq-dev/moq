# [S] Eliminate check tooling Cargo lock stall, 22x nextest loop, and FIFO tail

## Goal

`just gh test` finishes without stalling on `target/.cargo-lock` in
`bench/profile.test.py`, without spawning 22 serial `cargo nextest` processes in
`sh/rs/test-lints.test.py`, and without scheduling the slowest tooling tests at
the tail of an 8-worker queue.

## Plan

In live `main` queue run
([51708048897](https://github.com/moq-dev/moq/actions/runs/51708048897)),
`check tooling` took **99 s wall / 282 s CPU** (`release` queue: **40 s /
353 s**):

- `bench/profile.test.py` took **53.21 s** on CI vs **4.85 s** uncontended
  locally (`quest gate`) because `rs/xtask/src/jobs.rs:68-71` only exports
  `BENCH_XTASK` to `bench/relay.test.py` and `bench/profile.test.py:307` calls
  `sh/xtask`, stalling ~48 s on `target/.cargo-lock` while Rust builds run.
- `sh/rs/test-lints.test.py` (at line 65 of 74 in `sh/gh/test.txt`) took
  **77.72 s** on CI vs **3.29 s** uncontended locally because lines 48–87 run
  20 serial real `cargo nextest` invocations (plus 2 at lines 114–121) that
  contend on `CARGO_HOME` package-cache locks.
- Slowest remaining tests (`sh/dispatch-query.test.py` 16.19 s,
  `sh/rs/select.test.py` 11.80 s) sit at lines 28 and 52 of `sh/gh/test.txt`
  behind an 8-worker default (`CHECK_TOOLING_JOBS` at `rs/xtask/src/jobs.rs:32`).

Implementation:

1. **Export `BENCH_XTASK` to all tooling jobs (`rs/xtask/src/jobs.rs:68-71`,
   `bench/profile.test.py:307`)**:
   - Set `command.env("BENCH_XTASK", env::current_exe()?)` unconditionally for
     every job in `jobs.rs` (not just `bench/relay.test.py`).
   - Update `bench/profile.test.py:307` (and audit any other tooling test
     calling `sh/xtask`) to prefer `os.environ.get("BENCH_XTASK")` before
     invoking `sh/xtask`.
2. **Replace the 18 flag-permutation `cargo nextest` runs in
   `sh/rs/test-lints.test.py:48-87`**:
   - Test all `NEXTEST_NO_FAIL_FAST` and `--fail-fast`/`--ff`/`--no-fail-fast`/
     `--nff`/`--max-fail` argv/env permutations through a 1 ms `python3` argv
     probe (matching `test_nextest_wrapper_bounds_local_tokio_threads` at
     `sh/rs/test-lints.test.py:125`).
   - Keep 2 real `cargo nextest` end-to-end assertions (one verifying fail-fast
     stops at 1 failure, one verifying `NEXTEST_NO_FAIL_FAST=1` runs both +
     `--no-run`, plus the existing `test_clippy_warning_fails_test_build`).
3. **Order `sh/gh/test.txt` longest-first and scale default workers**:
   - Move the slowest tests (`sh/dispatch-query.test.py`,
     `sh/rs/select.test.py`, `bench/profile.test.py`, `sh/rs/test-lints.test.py`,
     `sh/api-diff/run.test.py`) to the top of `sh/gh/test.txt` so they start
     immediately instead of extending the tail.
   - In `rs/xtask/src/jobs.rs:28-33`, scale default `CHECK_TOOLING_JOBS` to
     `available_parallelism().min(16)` (keeping `CHECK_TOOLING_JOBS` override).
4. **Verify**:
   - Measure `quest gate just gh test` before and after, and confirm
     `bench/profile.test.py` succeeds without invoking `cargo` via `sh/xtask`
     even while `target/.cargo-lock` is held.

Public API: none. Wire: none.
