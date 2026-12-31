# [S] Fix reopened or switched camera timestamps wedging js/publish tracks

## Goal

Reopening, toggling, or switching a camera in `@moq/publish` (`js/publish`) never leaves a video rendition wedged in `"a keyframe must start after the previous group"` / `"must start with a keyframe"` (`js/hang/src/container/legacy.ts:227-231,270`): keyframes emitted across camera switches and encoder restarts always stamp strictly past the track's largest group (or rotate to a clean track identity when appropriate) and recover cleanly.

Non-goals: weakening `js/hang/src/container/legacy.ts`'s strict monotonic group-start invariant (`AGENTS.md` requires reused track identities to append strictly forward) or adding retry loops/silently swallowing errors.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` `0.23` audit of [#15085](https://github.com/moq-dev/moq/issues/15085)): ✅ diagnose and fix root cause ahead of `0.23.0` in `0.22.0` (patch-safe bug fix).

Context from [#15085](https://github.com/moq-dev/moq/issues/15085):
- Observed in `moq-dev/demos` `hang/app/test/media.browser.ts` (`1/24` Chromium runs toggling/switching fake cameras): uncaught `"a keyframe must start after the previous group"` (2 times, likely HD + SD) followed by ~80 `"must start with a keyframe"` errors because no group opens after the first throw.
- On `main`, `js/hang/src/container/legacy.ts:227-231` throws when `largest !== undefined && start < largest`, and in `js/publish/src/video/capture.ts:210-291` monotonic frame clamping (`held.frame`) is scoped to one capture stream instance rather than across device switches, track reopens, or shared broadcast-clock offsets.

Steps:
1. **Reproduce deterministically and confirm root cause**:
   - Inspect `js/publish/src/video/{capture,encoder,source}.ts`, `js/publish/src/broadcast.ts`, and `js/hang/src/container/legacy.ts` to trace how `VideoFrame.timestamp` (browser capture clock vs wall/broadcast clock offset) maps onto group start timestamps across camera stop/start, device switch, and `VideoEncoder` reconfigure/restart across multiple renditions (HD + SD).
   - Confirm whether the backward timestamp comes from (a) per-capture monotonic state resetting on camera switch/reopen, (b) `VideoEncoder` flushing/reordering a frame stamped before a previous track's `largest()`, or (c) millisecond truncation rounding two consecutive keyframes to the same or smaller tick than `track.largest()`.
2. **Fix the root cause cleanly**:
   - Ensure timestamp mapping / monotonic flooring persists across capture restarts and device switches for the same rendition track (or opens a new track identity if the timeline cannot continue monotonically), and ensure no stale frame from a superseded capture/encoder reaches `legacy.ts::encode()` after switch/stop.
   - Keep `js/hang/src/container/legacy.ts:227-231` fail-loud so genuine publisher bugs still throw immediately.
3. **Tests & verification**:
   - Add deterministic unit tests in `js/publish/src/video/` (covering camera reopen, device switch whose first frame has a smaller `VideoFrame.timestamp`, rapid HD+SD toggle, and same-millisecond keyframe boundary) verifying zero uncaught errors and continuous group delivery.
   - Run `just js fast publish`, `just js fast hang`, and `just check`.

Public API: none. Wire: none.

## Closes

- [#15085](https://github.com/moq-dev/moq/issues/15085)
