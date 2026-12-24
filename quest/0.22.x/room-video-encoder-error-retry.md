# [S] Expose video encoder error and retry on Local.Camera and Local.Screen

## Goal

`@moq/publish`'s `Video.Encoder` provides a `retry()` method to recover from a fatal encode failure without switching devices or settings, and `@moq/room`'s `Local.Camera` and `Local.Screen` each expose a read-only `error` getter and `retry()` method so apps can surface encoder failures and let users recover instead of leaving viewers frozen while capture still reads `live`.

Non-goals: exposing raw `Video.Encoder` instances on `Local.Camera` or `Local.Screen`, converting formatless `VideoFrame`s (`format === null`) through a 2D canvas, breaking public API changes, or wire format changes.

## Plan

Decided 2026-12-23 (maintainer, `/quest-import` on [moq-dev/moq#13433](https://github.com/moq-dev/moq/issues/13433)): ✅ expose a read-only `error` signal/getter and `retry()` method on both `Local.Camera` and `Local.Screen` in `@moq/room`, backed by a new `Video.Encoder.retry()` in `@moq/publish` (mirroring `Source.Camera.retry()` and `Watch.Video.Decoder.retry()` without exposing raw encoders), and drop the canvas conversion idea for formatless frames (only observed with Chromium's fake depth camera) (rejected: exposing raw encoders on `Local`; adding a 2D canvas conversion fallback for `VideoFrame.format === null`).

### Root cause on `origin/main`

1. In `js/publish/src/video/encoder.ts`:
   - Fatal `VideoEncoder` errors call `#abort` (`:743-749`), which latches the error on `(this.#slot.peek() ?? this.#local).error` and closes the track (`track.close()`).
   - `out.error` (`:301-303`) mirrors only the slot error; config/codec-probe failures in `#runCodec` (`:783-825`) and the other resolution steps (`:275-290`) call `#fail(effect)`, which only increments `#failures` (`:231,306-309`). Only the `@internal` `failed` computed (`:267-269`) combines `out.error` with `#failures`.
   - `#runCatalog` (`:756-764`) marks the rendition disabled and `#runRegister` (`:370-377`) stops `#encode` while `out.error` is set.
   - `#rearm()` (`:335-338`) clears the latched slot error so the broadcast serves the rendition again under a fresh track name (`Publication.rename` in `js/publish/src/publication.ts:169-171`), but `#rearm()` only runs on settings or capture changes (`#runSettingsRecovery` at `:311-314`, `#runCaptureRecovery` at `:319-333`). There is no public `retry()` method.
   - `Source.Camera.out.state` (`js/publish/src/source/camera.ts:169`) stays `live` because the `MediaStreamTrack` is still healthy. `<moq-publish>`'s `statusBadge` (`js/publish/src/ui/components/status-badge.ts:57-58,96`) already reports `"Video failed"` via `encoder.failed`, but `@moq/room` apps have no signal or retry hook.
2. In `js/room/src/local.ts`:
   - `Local` constructs `cameraHd`/`cameraSd` (`:245-261`) and `screenHd`/`screenSd` (`:277-293`) privately and does not expose their error state or any recovery method on `Local.Camera` (`:371-380`) or `Local.Screen` (`:396-411`).
   - `Local.Camera` and `Local.Screen` are exported interfaces in `js/room/api/index.api.md`, so `sh/api-diff/breaks.awk` rejects non-optional properties or methods added to them during `phase = "additive"`.

### Approach

- **`@moq/publish` (`js/publish/src/video/encoder.ts`)**:
  - Surface config/codec-probe failures through `out.error` as well as runtime encode aborts: store the active resolution/probe `Error` in `#fail(effect, err)` instead of only a bare count, and derive `out.error` from the slot error or the first active resolution/probe error so `out.error` and `failed` stay aligned. Keep `#runCodec` subscribed to the slot error (not the combined `out.error`) so a probe failure cannot self-trigger an infinite rerun loop.
  - Add `retry(): void` on `Video.Encoder` (an exported class, so a required method is additive under `just api-diff --deny`; mirroring `Source.Camera.retry()` in `js/publish/src/source/camera.ts:173-176` and `Watch.Video.Decoder.retry()` in `js/watch/src/video/decoder.ts:690-698`) with a plain doc line.
  - Keep `retry()` a no-op while healthy (`out.error` is undefined) or after `close()`.
  - When failed, clear any latched slot error via `#rearm()` (so the broadcast mints a fresh track name and restarts probing and encoding without requiring a new capture source, format, or `config`), and bump an internal retry signal read by `#runCodec` (when a probe failure is active) so failed codec probes rerun without disturbing a healthy encoder.
  - Update `EncoderOutput.error`'s doc comment (`js/publish/src/video/encoder.ts:127`) to note that it covers probe/config failures as well as encode failures and that `retry()` clears it.
- **`@moq/room` (`js/room/src/local.ts`)**:
  - Add `readonly error?: Getter<Error | undefined>` and `retry?(): void` to both `Local.Camera` and `Local.Screen`, each with a plain doc line. Mark them optional on the exported interfaces in `0.22.x` so `sh/api-diff/breaks.awk` and `just api-diff --deny` accept them as strictly additive during `phase = "additive"` (matching `#12296`); `Local` always populates both at runtime, and [js-telemetry-fields-required.md](/quest/0.23/js-telemetry-fields-required.md) drops `?` in `0.23`.
  - Derive `camera.error` as a read-only computed `Getter<Error | undefined>` over `cameraHd.out.error` and `cameraSd.out.error` (returning the first defined error, clearing once both are healthy), and derive `screen.error` identically over `screenHd.out.error` and `screenSd.out.error`. Because `Video.Encoder.out.error` includes probe failures, `camera.error` and `screen.error` surface both fatal encode aborts and codec-probe failures.
  - Implement `camera.retry()` to call `cameraHd.retry()` and `cameraSd.retry()`, and `screen.retry()` to call `screenHd.retry()` and `screenSd.retry()`. Because `Video.Encoder.retry()` is a no-op when healthy or closed, retrying a failed rendition leaves a healthy sibling rendition undisturbed and is safe after `local.close()`.
- **API reports**:
  - Update `js/publish/api/index.api.md` and `js/room/api/index.api.md` so the additive public API additions are reflected and pass `just api-diff --deny` under `phase = "additive"`.

### Verification

- **Unit tests in `js/publish/src/video/encoder.test.ts`**:
  - A fatal `VideoEncoder` error surfaces on `out.error` and stops encoding; calling `encoder.retry()` clears `out.error`, restarts encoding under a fresh track name without changing capture source, format, or settings, and resumes encoding frames.
  - A failed codec probe surfaces on `out.error` and recovers on `encoder.retry()` once a codec succeeds without looping while failed.
  - Calling `encoder.retry()` while healthy is a no-op (no re-probe, no track close or rename), and calling it after `close()` is a no-op.
- **Unit tests in `js/room/src/local.test.ts`**:
  - Extend `FakePipeline` with `out.error` and `retry()` tracking.
  - Verify `local.camera.error` and `local.screen.error` expose fatal encode and codec-probe errors from their `hd`/`sd` encoders as read-only getters and clear when recovered.
  - Verify `local.camera.retry()` and `local.screen.retry()` invoke retry on their encoders and recover without switching camera or screen devices.
- Run `just check` and `just api-diff --deny` covering `js/publish` and `js/room`.

Public API: additive (`Video.Encoder.retry()` in `@moq/publish`; optional `Local.Camera.error?`, `Local.Camera.retry?()`, `Local.Screen.error?`, `Local.Screen.retry?()` in `@moq/room`, made required in `0.23` by [js-telemetry-fields-required.md](/quest/0.23/js-telemetry-fields-required.md)). Wire: none.

## Closes

- [#13433](https://github.com/moq-dev/moq/issues/13433)

## Related

- [Make 0.22.x telemetry fields required in @moq/watch, @moq/publish, and @moq/room](/quest/0.23/js-telemetry-fields-required.md) - drops `?` from `Local.Camera.{error,retry}` and `Local.Screen.{error,retry}` in `0.23`
