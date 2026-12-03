# [S] Unify WGC capture pacing and frame repeats so capture never doubles fps

## Goal

Windows Graphics Capture (`rs/moq-video/src/capture/wgc/native.rs`) delivers at most the requested frame rate (rather than up to 2x fps when `FrameChannel::repeating` and `Pace` fire back-to-back), verified with a paused-clock unit test.

Non-goals: changing public `moq-video` capture APIs.

## Plan

Found during [moq-dev/moq#10316](https://github.com/moq-dev/moq/pull/10316), tracked in [moq-dev/moq#10332](https://github.com/moq-dev/moq/issues/10332).

`rs/moq-video/src/capture/wgc/native.rs` combines `FrameChannel::repeating(interval(rate))` (which maintains its own `Held::at` repeat timer in `rs/moq-video/src/capture/channel.rs`) with an independent `Pace::new(interval, ...)` inside `Capture::run`. Because repeats do not advance `Pace`, a repeat and a newly arrived frame can emit back-to-back (e.g. 15 frames in 10 s at 1 fps).

Steps:
- Unify pacing and repeat timing (for example, let `FrameChannel` own pacing or expose the last-delivered slot so a new frame takes the next interval slot instead of firing immediately after a repeat).
- Audit PipeWire and ScreenCaptureKit repeating channels (`rs/moq-video/src/capture/pipewire/`, `screencapture.rs`) for the same repeat-vs-arrival doubling at low frame rates and fix if shared.
- Add a paused-clock unit test verifying delivered frame count over a 10 s window at 1 fps does not exceed the target rate under alternating static and active periods.

Public API: none. Wire: none.

## Related

- [Verify WGC on real hardware](/quest/m3/capture-wgc.md) - open WGC hardware PR ([moq-dev/moq#10168](https://github.com/moq-dev/moq/pull/10168))

## Closes

- [#10332](https://github.com/moq-dev/moq/issues/10332)
