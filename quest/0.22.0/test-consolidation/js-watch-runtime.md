# [M] Cut simulated-time runtime overhead in js/watch playback, archive, replay, live-join, and seek tests

## Goal

Cut ~19-21 s of wall time from the five `@moq/watch` test files that account for 78.6% (26.83 s of 34.13 s) of `@moq/watch`'s Bun test runtime (`archive.test.ts`, `playback.test.ts`, `audio/replay.test.ts`, `live-join.test.ts`, `seek.test.ts`) without weakening any playback, archive rewind, A/V sync, or live-join assertion.

Non-goals: touching `audio/decoder.test.ts`, `video/decoder.test.ts`, `audio/ring-buffer.test.ts`, `audio/buffer.test.ts`, or `sync.test.ts` (owned by [js-watch-publish-signals](/quest/0.22.0/test-consolidation/js-watch-publish-signals.md)); raising Bun's 5 s per-test timeout; changing `@moq/watch` public APIs or playback behavior.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` empirical test audit): ✅ speed up the 5 uncovered `@moq/watch` runtime dominators in parallel with Wave 1's `js-watch-publish-signals.md` (which owns disjoint files and covers only 15.7% of `@moq/watch` runtime).

Measured local baseline (`azure-arm`, `quest gate bun test --reporter=junit` on `js/watch`, 34.13 s sum / 31.39 s wall):

- `js/watch/src/archive.test.ts`: **7.85 s** (23.0%, 30 tests)
- `js/watch/src/playback.test.ts`: **7.21 s** (21.1%, 41 tests; empirical `"good test"`, caught bugs in 6 `azure-x64` sessions)
- `js/watch/src/audio/replay.test.ts`: **4.78 s** (14.0%, 22 tests; caught bugs in 5 `azure-x64` sessions)
- `js/watch/src/live-join.test.ts`: **4.70 s** (13.8%, 20 tests)
- `js/watch/src/seek.test.ts`: **2.29 s** (6.7%, 34 tests)

Approach:

1. **`js/watch/src/archive.test.ts:17-155`** (7.85 s -> ~2.0 s):
   - Shrink `EDGE = 20 * GOP` (pre-writing 500 video + 1,000 audio frames on every one of 30 tests) and `MAX_AGE = 4s` to minimal spans that still exercise archive-past-max-age boundaries (e.g., `EDGE = 6 * GOP`, `MAX_AGE = 2s`).
   - Stop duplicating every rewind/seek/live-return scenario across both `shift: 0` and `shift: 100000`; keep one dedicated timeline-shift regression test exercising non-zero `shift` across seek, archive switch, and live return.
   - Ensure `afterEach` teardown safety matching [js-simulated-time-bun-timeout](/quest/0.22.0/test-flakes-9/js-simulated-time-bun-timeout.md).
2. **`js/watch/src/live-join.test.ts:80-91`** (4.70 s -> ~0.9 s):
   - Collapse the 20 linear tests (`2 delays x 10 join offsets: 0, 100, ..., 900`, each stepping 2 s at 2.67 ms quanta = 750 ticks) to the 3-4 boundary phases (`0` keyframe start, `200` within delay, `500` past delay, `900` right before next keyframe) across `[200, 500]` and shorten the post-join observation window once convergence holds.
3. **`js/watch/src/audio/replay.test.ts:24-155`** (4.78 s -> ~1.2 s):
   - Lines `57-155` simulate `paced(10)` (10 full seconds = 3,750 quanta, 2-4x per test) just to inject a single 100-200 ms burst at `i = 250` (5 s), even though line `125` already notes 1 s suffices. Move single-burst/missing-group/missing-frame faults to `i = 25` (0.5 s) over 2-3 s observation windows, keeping longer `STEADY` runs only where estimator convergence (`SETTLED`) requires it.
4. **`js/watch/src/playback.test.ts` and `js/watch/src/seek.test.ts`** (9.50 s -> ~4.0 s):
   - Profile the slowest individual tests in both files and cut redundant simulated seconds and repeated pre-roll frames while keeping every distinct behavioral assertion (especially `playback.test.ts`'s empirically proven bug-catching checks).
5. **Validation**: run `just ci` and `bun test --reporter=junit` on `js/watch` via `quest gate`, reporting before/after per-file timings, test counts, and `just js coverage` in `## Validation`.

Public API: none. Wire: none.

## Related

- [Replace browser mock harnesses and spy piles in js/watch, js/publish, and js/signals](/quest/0.22.0/test-consolidation/js-watch-publish-signals.md) - sibling quest owning the other `@moq/watch` test files
- [Prevent Bun 5 s timeouts from failing simulated-time JS tests and leaking state](/quest/0.22.0/test-flakes-9/js-simulated-time-bun-timeout.md) - coordinates `archive.test.ts` teardown and timeout headroom
- [Unblock JS dist lane, shard bun tests, and enable CI doc caches](/quest/0.22.0/dev-velocity/js-dist-doc-cache-and-test-sharding.md) - shards `@moq/watch` across CPU cores
