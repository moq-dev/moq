# [S] Isolate and speed up the DVR playback tests

## Goal

A DVR test in `js/watch/src/playback.test.ts` that times out restores the clock
and browser globals before the next test runs. The sealed and growing replays do
measurably less work, with the same assertions and Bun's 5 s limit.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`): ✅ fix the cleanup and the
cost (rejected: a higher timeout).

In a `just ci` at load ~90, the sealed replay timed out, the growing one then
failed on the wrong time, and four unrelated tests failed at once, apparently on
leaked globals.
https://github.com/moq-dev/moq/pull/12718 fixed this only in `replay()`. The DVR
tests (lines 126, 227, 276, and 321) still clean up with `using` and `finally`,
which don't run while a timed-out test is suspended in an `await`.

- **Isolation**: share `replay()`'s cleanup (line 384) with every DVR test
  instead of copying it. Bun's `onTestFinished` hook disposes the player,
  recording, sessions, and browser at once, waits for the advance in flight, and
  restores the clock last. Prove it as #12718 did: stall one test past 5 s in a
  scratch copy, then check that the next one sees the original globals and that
  nothing publishes or renders afterwards.
- **Cost**: the clock is already manual, so the time is CPU. Profile the sealed
  and growing replays, then cut repeated work in the fixture or the player. The
  audio groups are one lead: #12718 halved the PROBE replay by grouping packets
  at the publisher's cadence, but kept packet-sized groups here because DVR can
  start off a regular boundary. Keep every quantum, refresh, and assertion.

Record before and after on one core
(`taskset -c 0 bun test js/watch/src/playback.test.ts -t DVR`).

https://github.com/moq-dev/moq/pull/12847 edits the same file; merge around it.

Public API: none. Wire: none.

## Closes

- [#12889](https://github.com/moq-dev/moq/issues/12889)
