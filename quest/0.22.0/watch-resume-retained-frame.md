# [S] Hold the retained picture on video resume until decoded output catches up

## Goal

When `@moq/watch` briefly disables and re-enables video on the same live broadcast identity (such as toggling visibility or pausing/resuming while audio stays active), `Video.Decoder` holds the retained picture until decoded output from the resumed rendition catches up to the retained frame's timestamp, decoding cached preroll frames for references only without painting older frames (neither as an initial poster nor in scheduled output). A replacement publisher identity or a real timeline restart still presents immediately starting from zero.

Non-goals: changing rendition-switch catch-up behavior when an active rendition is already running, or changing Canvas2D/WebGPU renderer APIs.

## Plan

Taken from [#11950](https://github.com/moq-dev/moq/issues/11950), which includes a deterministic manual-clock + simulated-codec repro showing `1056 ms -> 0 ms -> 1122 ms` when only the cached keyframe emits before the first paint after a 10 ms video disable/re-enable on the same broadcast identity.

Guidance:

1. **Root cause in `js/watch/src/video/decoder.ts`**:
   - Disabling video (`js/watch/src/video/decoder.ts:316-329`) clears `#active` while keeping `#out.frame` (the retained picture at e.g. `1056 ms`).
   - On re-enable for the same broadcast identity (`!republished`, `#stream.path === active.path && #stream.closed === active.closed`), `#active` is `undefined`, so promotion (`js/watch/src/video/decoder.ts:408-416`) skips the `caughtUp(...)` gate and promotes the new `Rendition` immediately.
   - Because the fresh `Rendition` starts with `this.timestamp.peek() === undefined`, its late-frame check (`#late`, `js/watch/src/video/decoder.ts:1103-1106`) accepts the cached keyframe at `0 ms` and paints it over the retained `1056 ms` picture before subsequent frames catch up to `1122 ms`.
2. **Fix in `js/watch/src/video/decoder.ts`**:
   - Carry the retained picture's timestamp (and its owning broadcast identity / stream identity) into resume handling so when video re-enables on the same broadcast identity with a retained picture:
     - The resumed `Rendition` decodes cached preroll frames for reference state without presenting frames older than the retained timestamp (covering both the initial poster path and normal scheduled output).
     - `#out.frame` keeps the retained picture untouched until decoded output reaches or passes the retained timestamp (or use the same catch-up floor/gate used for active switches).
   - Ensure a replacement publisher (`republished === true`), a broadcast change/offline clear, or a genuine timeline restart (where frames reset to `0` after a discontinuity/rewind) clears the floor and presents from zero without freezing on the old retained frame.
3. **Tests**:
   - Port the deterministic manual-clock repro from [#11950](https://github.com/moq-dev/moq/issues/11950) into `js/watch/src/video/decoder.test.ts`, testing both callback schedules (only the cached keyframe emitted before first paint, and all cached output emitted before first paint) and asserting zero backward paint (`1056 -> 1122`, never `1056 -> 0 -> 1122`) while still decoding all preroll frames for references.
   - Add regression cases verifying a replacement publisher identity (`republished`) and a genuine timeline restart still present starting at `0` immediately.

Public API: none. Wire: none.

## Closes

- [#11950](https://github.com/moq-dev/moq/issues/11950)
