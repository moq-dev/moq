# [XS] @moq/clock: move dual-copy declaration check out of bun test's 5 s timeout

## Goal

Move `@moq/clock`'s cross-copy `.d.ts` assignability check out of `bun test`'s
default 5 s per-test timeout into `just js check` (`check_dist()`), so
`just js test` never flakes on `js/clock/src/copies.test.ts` under a loaded
merge queue while `just js check` verifies emitted declarations whenever
`js/clock` changes.

Non-goals: raising the bun test timeout to mask compiler latency, or dropping
cross-copy declaration verification.

## Plan

Auto-planned per [questline](/quest/README.md) from merge-queue flake
[moq-dev/moq#10801](https://github.com/moq-dev/moq/issues/10801) (culprit:
[moq-dev/moq#10305](https://github.com/moq-dev/moq/pull/10305), failed on
[run 47556574271](https://github.com/moq-dev/moq/actions/runs/47556574271/job/145788071734)).

Guidance:

- Root cause verified in `js/clock/src/copies.test.ts:68-125`: the test runs two
  synchronous `Bun.spawnSync(["bun", "x", "tsc", ...])` subprocesses (full
  declaration emit, then consumer type check) inside Bun's 5 s unit-test
  timeout while `sh/js/workspace.py` runs every JS package test suite in
  parallel alongside `check rs` and `lint-changed`.
- Move the emitted `.d.ts` dual-copy check from `just js test` into
  `check_dist()` in `sh/js/workspace.py:279-293` (which already runs after
  `scripts("build")` emits `js/clock/dist/*.d.ts`, beside
  `dist-imports.test.mjs`) so it reuses the built declarations and runs under
  `just js check` instead of a 5 s unit test timeout. Confirm `sh/js/workspace.py`
  runs this check whenever `@moq/clock` is selected by a `js/clock` change, and
  keep the fast runtime tests (`copies.test.ts:20-66`) in `bun test`.

Public API: none. Wire: none.

## Closes

- [#10801](https://github.com/moq-dev/moq/issues/10801)
