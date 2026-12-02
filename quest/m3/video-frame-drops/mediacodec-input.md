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
  Output drained during a wait that then times out still reaches
  subscribers: it sits in the backend's `ready` queue, which the sink moves
  only after a successful `encode` or `flush` today, so move it on this error
  too, before the caller ends the track.
- Blocking builds no queue: each capture rendition takes the newest frame
  it hasn't seen once its last encode returns, and counts the ones it missed
  in `stats().skipped` (`encode/capture.rs`), so its skips are visible. It
  does cost latency: a frame taken before a wait enters the codec up to the
  bound late with its capture timestamp, and output drained during the wait
  reaches the caller only after `encode` returns. Rewrite `INPUT_TIMEOUT`'s
  comment ("a live encoder that blocks instead builds latency it can never
  give back") to that bounded cost.
- Removing the drop does not by itself put a cut on its frame: `submit`
  requests a sync frame before waiting for an input buffer, and Android
  promises one only "soon", so the codec may key an earlier frame still in
  flight. Request the sync frame once the cut frame's input buffer is in
  hand, and keep `keyframe_pending` until an output key frame whose sample time
  (the codec's monotonic `sample_time()`, which it echoes on the matching
  output) is at or after the cut frame's, so the cut never lands early. Not
  the source timestamp, which two accepted frames can share. Test cuts under
  input-buffer pressure, including frames with equal source timestamps.
- Test on a device or emulator (`just rs android-test`): frames fed faster
  than the codec drains each come out as one access unit, in order.

Public API: none. Wire: none.

## Related

- [The frame-drop setting](/quest/m3/video-frame-drops/setting.md) - rules out the rate-control drops
- [MediaCodec resume after flush](/quest/m3/mediacodec-resume-after-flush.md) - the same backend's input path
- [#10105](https://github.com/moq-dev/moq/issues/10105) - the request, closed by the epic
