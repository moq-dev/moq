# [XS] Keep js/watch late audio burst replay test within Bun's 5 s limit

## Goal

The late-burst test (`keeps a hole a late burst fills once the clock passed the group past it`) in `js/watch/src/audio/replay.test.ts` finishes reliably well within Bun's 5 s per-test deadline during a loaded full JS test run while preserving its delayed-group and stretch-on vs stretch-off skip assertions.

Non-goals: raising Bun's test timeout, dropping either stretch mode, or weakening the skip warning assertions.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12034](https://github.com/moq-dev/moq/issues/12034) (observed during local CI on [moq-dev/moq#11619](https://github.com/moq-dev/moq/pull/11619), where `js/watch/src/audio/replay.test.ts:238-249` timed out at 5.22 s against Bun's 5 s deadline).

Approach:

1. **Profile**: time both 10-second simulated replays (`paced(10, held)` and `observed(10)`) in `js/watch/src/audio/replay.test.ts:238-249` (isolated and pinned to one core with `taskset`).
2. **Trim unneeded simulated duration or replay overhead**: check how early the audio ring settles before releasing the held 10-group burst (matching line 126's 1 s pattern and [moq-dev/moq#9781](https://github.com/moq-dev/moq/pull/9781)) so the test simulates only the seconds needed to establish steady playback, hold and release the late burst out of order, and observe zero skips with stretch enabled vs skips (`warn` called) with `stretch: 0`.
3. **Verify**: confirm the trimmed test still distinguishes stretch-on (`warn` not called) from `stretch: 0` (`warn` called), fails if stretch handling is broken, and finishes well under 5 s during a full `just js test` run.

Public API: none. Wire: none.

## Closes

- [#12034](https://github.com/moq-dev/moq/issues/12034)
