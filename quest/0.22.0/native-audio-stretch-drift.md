# [M] Stop native playback cycling between bridges and speed-ups below a feasible delay

## Goal

Native audio playback (`moq play` / `moq-audio`) at a fixed delay settles without steady-state acceleration: `accelerated` stops climbing on a healthy stream, and the stretch stops splicing every few hops.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11019](https://github.com/moq-dev/moq/issues/11019)):
- ✅ Plan in `0.22.x` as a bug fix in shipped native playback (rejected: deferring to `0.22.x-later`; closing).

Found in [moq-dev/moq#11446](https://github.com/moq-dev/moq/pull/11446), which fixed the WSOLA splice phase jumps (allowance-clamped bridge ranges) and left this:
- No clock or anchoring mismatch: the lag against `heard` and the `Sink::due` re-anchor are exact. `--delay 100ms` and the default estimated delay (92 ms on the harness) converge with `accelerated` flat.
- At `--delay 50ms` on the `test/native-play` sink (21 ms output latency, 512-frame device period, 20 ms Opus frames), the clock asks for about 1,030 frames buffered on average, below the bridge's cushion (2 hops + a device read = 1,472 frames) once the 960-frame arrival sawtooth is counted. Speed-ups take depth down to the cushion; the next sawtooth trough falls below it; an urgent bridge repeats about 600 frames; the speed-up removes them again. About 3% of hops bridge, net movement is zero, the playhead trails the clock by about 28 ms, and `accelerated` (forward shifts only) climbs about 5%.
- The cycle persists at 72 ms (device + cushion + one frame) and nearly stops at 80 ms, so a formula floor would also need an arrival-jitter term.
- Verify with a ring test whose clock asks for less than the cushion plus a frame sawtooth (`accelerated` settles), and repeated `--metrics` runs at `--delay 50ms`.

Public API: depends on the decision. Wire: none.

## Waiting

- Maintainer: How should native playback behave at a fixed delay below what the stretch needs (device latency + bridge cushion + arrival sawtooth + jitter)?
  - Speed up only on persistent depth (Recommended) - feed the speed-up bound the lowest depth over a recent window (about the 500 ms gain) instead of the instant depth, in the shared rule, Rust and JS, with regenerated corpus; splicing stops, the playhead sits behind the clock by what the cushion needs (about 28 ms of A/V lag at 50 ms here, as today on average), and the requested latency is kept
  - Floor the clock's delay - raise a native fixed delay to device latency + cushion + one frame + a jitter margin so audio converges onto a later clock and video waits with it; keeps lip sync but overrides the user's delay, needs the device period exposed through `playout::Sink` (public API), and still needs a jitter term the fixed path does not have
  - Document it as expected - a fixed delay is taken literally, so too small a one costs splices; keep the behavior, count bridges in the metrics beside `accelerated`, and close the drift half of the issue

## Closes

- [#11019](https://github.com/moq-dev/moq/issues/11019)

## Related

- [Audio recovery bounds on congestion and native step](/quest/0.22.x/audio-recovery-bounds.md) - native Opus `step` 12 s outlier likely shares this root cause
