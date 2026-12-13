# [S] Render the first video frame immediately in moq play while the jitter buffer fills

## Goal

`moq play` decodes and displays the first video frame as soon as it arrives, even while playback is paused waiting for enough frames in the jitter buffer, matching `@moq/watch`'s immediate poster rendering without starting the stall detector early; and `@moq/watch` has explicit regression coverage confirming the first frame paints immediately both while waiting for jitter-buffer startup (`delay > 0` / `lookahead > 0`) and while `paused: true`.

Non-goals: changing the steady-state audio/video jitter-buffer target, `Sync` anchor math, or public CLI flags.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ require immediate first-frame rendering while playback is paused waiting for the jitter buffer, alongside the latency audit's startup and steady-state fixes.

Audit findings:

1. **`moq play` holds decode until `due - DECODE_AHEAD` (`rs/moq-cli/src/play/video.rs:386-394`)**: `Video::resume` refuses to submit the first access unit to the decoder until `presentation.due(owed) - DECODE_AHEAD (100 ms)`. Whenever playout delay exceeds 100 ms (every cold start with audio, since `moq_audio::jitter::Estimator` starts at 120 ms, or any `--delay > 100ms`), frame 0 is not even decoded during the jitter-buffer wait. Decode the first picture of a fresh timeline immediately regardless of `DECODE_AHEAD` (continuing until the codec produces its first output picture when a decoder needs >1 input unit).
2. **`moq play` holds window present until `due <= now + 2ms` (`rs/moq-cli/src/play/window.rs:269-297`)**: `App::redraw` only renders frames returned by `presentation.present(..., now + VIDEO_EARLY_TOLERANCE)`, leaving the window solid black until the full jitter-buffer delay elapses. Present the first decoded frame immediately on the surface as a poster (keeping the frame queued or retaining its scheduled handoff so normal paced playback starts on time at `due`), and keep `ScreenState::Starting` (`rs/moq-cli/src/play/window.rs:170-208`) until the first scheduled frame is due so the 500 ms stall timer never false-fires while waiting for the jitter buffer (mirroring `@moq/watch`'s `Playback::starting` in `js/watch/src/video/decoder.ts:529-534`).
3. **`@moq/watch` verification (`js/watch/src/video/decoder.ts:751`, `js/watch/src/player.ts:275-280`)**: `@moq/watch` already sets `this.frame.set(frame.clone())` immediately before `await this.clock.wait(timestamp, signal)` and downloads a single paused poster frame when `paused: true`. Verify existing tests cover both live jitter-buffer wait (`delay > 0`, `lookahead > 0`) and `paused: true` cold starts, and add any missing test cases.

Verify `moq play` with a deterministic test driving `Video::resume` + `Presentation` at a large playout delay (e.g. 500 ms) asserting that frame 0 decodes and presents immediately at `t = 0` while frame 1 waits for the presentation schedule and `Screen` records 0 stalls.

Public API: none. Wire: none.

## Related

- [Start @moq/watch playback as soon as the preferred rendition passes its codec probe](/quest/0.22.0/watch-preferred-probe-start.md) - cuts local codec-probe delay before first frame
- [Audio continuity, video freeze budgets, and ABR adaptation under bufferbloat](/quest/0.22.0/audio-bufferbloat-av.md) - end-to-end A/V playback verification
