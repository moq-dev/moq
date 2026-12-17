# [S] Keep js/watch 2,000-frame retention test within Bun's 5 s limit

## Goal

The 2,000-frame retention test (`a long subscription through the player path leaves nothing behind`) in `js/watch/src/retention.test.ts` finishes reliably well within Bun's 5 s per-test deadline during a loaded full JS test run while preserving its reaction and listener leak checks.

Non-goals: raising Bun's test timeout, weakening the `< 100` retained reaction/listener bounds, or shrinking `frameCount` below 2,000 unless profiling rules out a runtime scaling bug.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12036](https://github.com/moq-dev/moq/issues/12036) (observed during local CI on [moq-dev/moq#11619](https://github.com/moq-dev/moq/pull/11619), where `js/watch/src/retention.test.ts:100-169` timed out at 7.86 s against Bun's 5 s deadline even after [moq-dev/moq#10508](https://github.com/moq-dev/moq/pull/10508) isolated it onto a manual clock).

Approach:

1. **Profile**: profile the 2,000-frame loop in `js/watch/src/retention.test.ts:100-169` (isolated and pinned to one core with `taskset`), measuring time across:
   - The `pendingListeners` / `pendingReactions` instrumentation (`Promise.prototype.then` / `Signal.changed` spying overhead).
   - Potential O(N²) work across the 2,000 live groups retained in the track cache (2,000 × 1 ms = 2 s simulated time < 30 s idle cache window).
   - Sync/presentation `clock.jump` and `effect.race` overhead per frame.
2. **Fix the measured bottleneck**:
   - If profiling reveals an O(N²) or superlinear path in production `@moq/net` / `@moq/hang` / `@moq/watch` group/cache/sync handling, fix the production scaling bug first and keep `frameCount = 2000`.
   - If the overhead is in the test's spy wrappers (`pendingListeners` / `pendingReactions`), optimize the leak measurement without reducing leak-detection sensitivity.
   - Only consider adjusting `frameCount` if profiling proves linear per-frame cost with no production or spy bottleneck and the remaining count still exceeds the retained-window ceiling by an order of magnitude.
3. **Verify**: record before/after timings, verify an intentional listener/reaction leak still fails the test, and confirm it finishes comfortably under 5 s during a full `just js test` run.

Public API: none. Wire: none.

## Closes

- [#12036](https://github.com/moq-dev/moq/issues/12036)
