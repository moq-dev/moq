# [S] Prime every AAC encoder start in @moq/publish with a silent frame

## Goal

Every AAC encoder start and restart in `@moq/publish` preserves the first real audio samples on Windows Chrome and Safari without shifting the published media timeline, so the start of a turn (after initial start, mute/unmute, disable/enable, capture gap, or `Audio.Encoder.flush()`) is not silently dropped.

Non-goals: runtime-probing for first-frame loss before priming, changing Opus startup behavior, or changing the wire or catalog format.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13960](https://github.com/moq-dev/moq/issues/13960)): ✅ prime every AAC start in `@moq/publish` by publishing one silent priming frame stamped one frame early (rejected: priming only when a runtime probe detects loss).

Verified state on `main`:
- `js/publish/src/audio/encoder.ts:35`: `AAC_FRAME_SAMPLES = 1024`.
- `js/publish/src/audio/encoder.ts:1299-1326`: `submit` stamps each frame earlier by `resolved.shift` (the probed AAC priming delay) and tracks `contiguous`, `ended`, and `offset` so chunks stay monotonic and gap markers agree with emitted audio.
- `js/publish/src/audio/encoder.ts:1330-1356`: `encode` submits `AudioData` directly to `AudioEncoder` with no leading silent frame on fresh/restarted AAC instances.
- `js/publish/src/audio/encoder.ts:1737-1739`: `PROBE_IMPULSE = 1_500` already sits past the first 1024 samples because some AAC encoders read the first frame as silence, while live audio does not prime around that region.

Implementation guidance:
- On every fresh or restarted AAC `AudioEncoder` instance in `js/publish/src/audio/encoder.ts` (initial start, restart after `flush()`, disable/enable, mute/unmute, or capture gap that starts a new epoch), submit one 1024-sample silent priming frame ahead of the first real frame, stamped one AAC frame (`AAC_FRAME_SAMPLES / sampleRate`) earlier than the first real frame's timestamp (clamped cleanly at `Duration.ZERO` if needed so timestamps remain non-negative and monotonic with `ended`/`offset`).
- Keep `recent` backlog, `contiguous`, `sink.next`, and `ended` aligned with real audio boundaries so the priming frame does not shift the published timeline, break discontinuity markers, or double-prime when replaying history or restarting after `flush()`.
- Verify with unit tests in `js/publish/src/audio/` that an impulse 40 samples into a turn survives initial start and post-`flush()` restart on AAC without shifting subsequent timestamps, while Opus remains unchanged.
- Validate on Windows Chrome and Safari (the real browser AAC encoders where first-frame attenuation/priming differs from Linux/Opus).

Public API: none. Wire: none.

## Closes

- [#13960](https://github.com/moq-dev/moq/issues/13960)
