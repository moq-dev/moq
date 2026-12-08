# [XS] @moq/publish: handle frameRate 0 from canvas.captureStream(0)

## Goal

Let `@moq/publish` encode `canvas.captureStream(0)` tracks by treating
non-positive source frame rates as unknown (falling back to 30 fps) and
rejecting non-positive explicit `user.frameRate`, preventing WebCodecs probe
failures and division-by-zero hazards.

Non-goals: changing capture pacing or adding runtime frame-rate measurement.

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10794](https://github.com/moq-dev/moq/issues/10794)): ✅ ignore
non-positive `sourceFrameRate` and reject non-positive explicit
`user.frameRate`.

Guidance:

- Root cause verified in `js/publish/src/video/encoder.ts:262,1043-1045`:
  `sourceFrameRate(source)` returns `track.getSettings().frameRate`, which is
  `0` for `canvas.captureStream(0)` (manual `requestFrame()` mode). Nullish
  coalescing (`user.frameRate ?? sourceFrameRate(source) ?? 30`) preserves `0`,
  so `VideoEncoder.isConfigSupported` rejects every candidate codec (`no
  supported codec`). Even past probing, `encoder.ts:668` and `encoder.ts:1174`
  divide by `config.framerate ?? 30`.
- Sanitize `sourceFrameRate(source)` to return `undefined` unless
  `Number.isFinite(rate) && rate > 0` (covering both `captureStream(0)` and
  `FrameSource { frameRate: 0 }`).
- Validate explicit `user.frameRate` up front (throw if provided and
  `!Number.isFinite(user.frameRate) || user.frameRate <= 0`, matching
  `maxScale` at line 884 and `join` at line 871).
- Update `FakeVideoEncoder.isConfigSupported` in `encoder.test.ts` to reject
  `framerate <= 0`, and add tests covering `captureStream(0)` / `frameRate: 0`
  sources and invalid `user.frameRate`.

Public API: none (invalid `user.frameRate <= 0` now fails loud at setup).
Wire: none.

## Closes

- [#10794](https://github.com/moq-dev/moq/issues/10794)
