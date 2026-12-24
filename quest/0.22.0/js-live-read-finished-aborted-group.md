# [S] End JS live reads of finished tracks after aborted groups

## Goal

A JS live read of a finished track always ends, whatever groups were aborted.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) and zero wire changes; scope the fix to `js/net` (with deterministic JS regression tests, including `min: null` with `max > 0` as `js/hang/src/container/consumer.ts:55` sends since [#13477](https://github.com/moq-dev/moq/pull/13477)).

## Plan

### Root cause & exposure

- A JS live read of a finished track hangs forever when one or more groups were aborted.
- Exposure widened after [#13477](https://github.com/moq-dev/moq/pull/13477), because `js/hang/src/container/consumer.ts:55` now sends `live: { min: max?.isZero() ? Duration.ZERO : null, max }` (`min: null` whenever `max > 0`).

### 1. Reproduce with deterministic failing tests

- Add deterministic failing tests in `js/net` (`js/net/src/track.test.ts` and/or `js/net/src/window.test.ts`) where a track finishes after aborted groups (covering aborted groups at the start, middle, and tail of the track, including when the only group(s) were aborted) and a live subscriber reads with `min: null, max > 0` as well as `min: 0, max: 0` (`Start::LATEST`). Assert that every live read reaches track end instead of hanging.

### 2. Fix live-join placement and completion in `js/net`

- After [drop-lite-07-min-age.md](/quest/0.22.0/drop-lite-07-min-age.md) removes per-`Min Age` relay join-placement state, fix live-join placement and end-of-track resolution in `js/net/src/track.ts` and `js/net/src/window.ts` (plus `js/net/src/resume.ts` if route-switch readers share the hang) so an aborted group on a finished track never leaves a live reader waiting for a live edge or group that can no longer arrive.
- Cross-check the behavior against `rs/moq-net` so Rust and JS live reads agree on finished tracks with aborted groups.

### 3. Verification

- Confirm the new regression tests fail before the fix and pass after.
- Run `just check` (and `just test interop --all` if wire/session handling changes).

Public API: none (behavior-only bug fix). Wire: none.

## Required

- [Stop using Min Age on moq-lite-07 and delete relay join-placement state](/quest/0.22.0/drop-lite-07-min-age.md) - removes per-`Min Age` relay join-placement state in `js/net/src/window.ts` and `js/net/src/track.ts` before changing live-join completion on finished tracks

## Closes

- [#13539](https://github.com/moq-dev/moq/issues/13539)

## Related

- [Fix live-join Delay defaults and superseded join-group startup buffering](https://github.com/moq-dev/moq/pull/13477) - widened exposure by sending `min: null` whenever `max > 0`
