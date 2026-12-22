# [XS] Keep the JS fold property test inside Bun's 5 s budget

## Goal

The JS property test `"a fold writes off only keys stale by their own successor"` (`js/net/src/track.test.ts`) cannot hit Bun's default 5 s timeout under `just ci` load, with its coverage (`numRuns` and checked invariants) and the 5 s timeout unchanged.

## Plan

Imported 2026-12-21 from [#12748](https://github.com/moq-dev/moq/issues/12748) under the maintainer's flake rule in [quest/README.md](/quest/README.md) (found in a local `just ci`, where the test timed out once at 5019 ms against Bun's 5000 ms default). Keeps every rule in [test-flakes-6](/quest/0.22.x/test-flakes-6/README.md): fix the root cause, never raise the timeout, add retries, or weaken assertions.

### Evidence

- `js/net/src/track.test.ts:8738` runs `fc.assert(..., { numRuns: 200, ... })` (`numRuns: 200` at line 8834).
- Inside the `Delivered.prototype.foldBelow` spy (`js/net/src/track.test.ts:8788-8791`), the test checks every key in every gap with `expect({ key, stale: hooks.staleAt(reader, key).expired() }).toEqual({ key, stale: true })`, roughly 12,800 `expect().toEqual()` calls and temporary object allocations per run.
- Triage ran the filtered test file twice at 386 ms and 375 ms, so CPU contention during full `just ci` is the likely trigger, though unproven, and a rare slow random seed was not searched for.

### Steps

- Profile the test and check whether specific fast-check seeds produce disproportionately expensive gap scans or `foldBelow` work (measure without loading the shared host, e.g. pin the test process with `taskset` if checking contention sensitivity).
- Remove the per-key assertion overhead in the `foldBelow` spy (starting with replacing the ~12,800 `expect(...).toEqual(...)` calls and object allocations with a plain comparison that throws an informative `Error` on mismatch) and eliminate any additional hot-path waste uncovered by profiling while keeping `numRuns: 200`, the `examples` seed case, and every checked invariant intact.
- Keep Bun's default 5 s timeout unchanged and record before/after timings in PR `## Validation`.

Public API: none. Wire: none.

## Closes

- [#12748](https://github.com/moq-dev/moq/issues/12748)

## Related

- [Keep js/room WatchingLiveAliases state exploration inside Bun's 5 s budget](/quest/0.22.x/test-flakes-6/0-js-room-watching-live-aliases.md) - related Bun 5 s timeout under `just ci` load ([#12659](https://github.com/moq-dev/moq/issues/12659))
