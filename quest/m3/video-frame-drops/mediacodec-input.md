# [S] MediaCodec waits for an input buffer instead of dropping the frame

## Goal

The MediaCodec encoder never drops a frame `encode` accepted. With frames
in flight and no free input buffer, it collects output and asks again until
a buffer frees, and fails the encode, naming the codec wedged, if none frees
within the second it already gives an idle codec. A throughput drop then
can't undo [the frame-drop setting](/quest/m3/video-frame-drops/setting.md)'s
`Never`, which governs rate control only. Non-goal: a drop counter.

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[#10105](https://github.com/moq-dev/moq/issues/10105)): ✅ fix this
throughput drop in its own PR, apart from the frame-drop setting, as the
reporter proposed (rejected: leaving it).

Today (`rs/moq-video/src/encode/backend/mediacodec.rs`): `submit()` dequeues
an input buffer with `INPUT_TIMEOUT` (10 ms) while `pending` holds frames,
and on `TryAgainLater` logs at debug and returns `Ok(())` without the frame.
Nothing counts it: the capture loop's `report_skipped` sees only frames it
never handed to an encoder. With nothing in flight it already waits
`IDLE_INPUT_TIMEOUT` (1 s) and errors.

- One path for both: on `TryAgainLater`, `drain(OUTPUT_TIMEOUT)` (collecting
  output is what frees an input buffer, as `signal_end_of_input` already
  does) and dequeue again with a short wait, until a buffer frees or 1 s has
  passed since the first try, then return `Error::codec` with the wait and
  the frames in flight. Delete the drop branch and the busy/idle split,
  which exists only to pick drop or error; keep one constant for the bound.
- Blocking costs a live track nothing: each capture rendition takes the
  newest frame it hasn't seen once its last encode returns, and counts the
  ones it missed in `stats().skipped` (`encode/capture.rs`), so a waiting
  `submit` builds no queue and its skips are visible. Rewrite
  `INPUT_TIMEOUT`'s comment ("a live encoder that blocks instead builds
  latency it can never give back"), which no longer holds.
- With no drop, a cut always lands on the frame it came with; delete what of
  `keyframe_pending` only the drop needed, keeping the carry across an error
  if the contract still needs it.
- Test on a device or emulator (`just rs android-test`): frames fed faster
  than the codec drains each come out as one access unit, in order.

Public API: none. Wire: none.

## Related

- [The frame-drop setting](/quest/m3/video-frame-drops/setting.md) - rules out the rate-control drops
- [MediaCodec resume after flush](/quest/m3/mediacodec-resume-after-flush.md) - the same backend's input path
- [#10105](https://github.com/moq-dev/moq/issues/10105) - the request, closed by the epic
