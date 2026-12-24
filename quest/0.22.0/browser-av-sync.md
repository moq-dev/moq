# [M] Fix browser A/V sync across watch display delay and publish audio capture

## Goal

Browser playback (`@moq/watch`) and browser capture (`@moq/publish`) stay A/V
synchronized both browser-to-browser and cross-client (browser <-> native `moq`),
eliminating the ~30 ms display-delay lag on `@moq/watch` and the ~15-27 ms late
audio timestamping on `@moq/publish` measured in
[moq-dev/bench#109](https://github.com/moq-dev/bench/pull/109) so clean-link
cross-client runs stay well within the bench +/-30 ms lip-sync gate.

Boundaries and non-goals: no public API changes (`just api-diff --deny` passes)
and no wire format changes; keep `@moq/publish` audio `out.root` on a Web Audio
graph and keep `@moq/watch` `sync.now()` / `sync.position()` anchored to
presentation time so audio playout and `test/audio-quality` `av_lag_ms` budgets
do not regress.

## Plan

### Settled decisions

- Decided 2026-12-24 (maintainer, `#13684` triage): ✅ fix both `@moq/watch`
  video display delay and `@moq/publish` audio capture timestamping together in
  one `[M]` quest and one PR in `0.22.0` (rejected: fixing only `@moq/watch` or
  only `@moq/publish` first, because the two ~20-30 ms errors currently cancel
  browser-to-browser so landing either side alone worsens browser-to-browser lip
  sync).
- Decided 2026-12-24 (maintainer, `#13684` triage): ✅ on `@moq/watch`, release
  video frames early by a measured display refresh interval while keeping
  `timing: "media"` and handling tab backgrounding, variable refresh, and
  non-DOM/worker fallbacks cleanly with no public API or wire change (rejected:
  switching playback to `timing: "animation"` without early release, which still
  misses a refresh and stalls when background tabs throttle `requestAnimationFrame`;
  hardcoding a fixed 60 Hz / 16.67 ms offset across displays).
- Decided 2026-12-24 (maintainer, `#13684` triage): ✅ on `@moq/publish`, trace
  the actual Web Audio / `AudioWorklet` / `MediaStreamTrack` input buffering
  latency before fixing audio capture timestamping rather than guessing a
  constant offset (rejected: subtracting an unmeasured hardcoded constant).

### Root causes (verified against source)

1. **`@moq/watch` ignores display scanout delay**:
   - Audio already compensates for speaker latency: `AudioBuffer.#observeOutput`
     and `AudioBuffer.#sounding` (`js/watch/src/audio/buffer.ts:478-506`) read
     `AudioContext.baseLatency`, `outputLatency`, and `getOutputTimestamp()`,
     rendering audio early and reporting speaker `output` into `Sync` via
     `TrackDelay` (`js/watch/src/audio/decoder.ts:328`).
   - Video does not account for display latency: `Watch.Video.Renderer`
     (`js/watch/src/video/renderer.ts:90-100`) constructs `Video.Renderer` with
     `timing: "media"`, so `js/video/src/renderer.ts:224` draws synchronously as
     soon as `Rendition` wakes from `this.clock.wait(timestamp, signal)`
     (`js/watch/src/video/decoder.ts:1022`). The compositor does not put that
     canvas on screen until the next display refresh plus compositor pipeline
     latency (~1-2 refreshes, measured as 33-34 ms at 60 Hz in `#13684`:
     painted at 82-83 ms, on screen at 115-117 ms, sound heard at 82-89 ms).

2. **`@moq/publish` stamps captured microphone audio late**:
   - `capture-worklet.ts:13` posts `rendered: Date.now()` from
     `AudioWorkletProcessor.process()`, and `js/publish/src/audio/capture.ts:259-263`
     computes `captured = MediaClock.capture(now()) - delay - quantumDuration`.
   - That subtracts only main-thread message delivery delay (`wall - rendered`)
     and one 128-sample render quantum (~2.67 ms at 48 kHz).
   - `Drift.observe` (`js/publish/src/audio/drift.ts:16-18, 65-93`) takes the
     per-second window minimum (`low`). Because a render callback of length
     `AudioContext.baseLatency` runs all of its 128-sample quanta at nearly the
     same wall time, the last quantum in each callback is already dated at
     `rendered - quantumDuration` (apart from pre-callback buffering), so
     `Drift`'s window minimum already strips `baseLatency` in steady state
     (though an anchor taken on the first quantum of a burst still slews off at
     `MAX_ADJUST = 2000 ppm`).
   - What `Drift` cannot remove is constant input/graph latency *beyond* the
     render callback span (`MediaStreamTrack` capture buffering /
     `getSettings().latency`, `MediaStreamAudioSourceNode` input FIFO buffering,
     and any capture-anchor difference vs `Video.Capture` at
     `js/publish/src/video/processor.ts:57-83`, which anchors on
     `MediaStreamTrackProcessor` frame arrival or `metadata.captureTime`),
     leaving a permanent 15-27 ms late audio offset.

### Implementation plan

#### 1. `@moq/watch` display-delay lead (`js/watch/src/video/`, `js/watch/src/sync.ts`)

- **Measure display refresh interval cleanly**:
  - Add an internal display-refresh estimator used by `Watch.Video.Renderer`
    (`js/watch/src/video/renderer.ts`) when a canvas is attached and
    `requestAnimationFrame` is available.
  - Sample consecutive `requestAnimationFrame` callback deltas in bounded short
    bursts while visible (`!document.hidden`) rather than spinning a permanent
    idle `rAF` loop. Filter out outliers (duplicates, dropped frames, or
    throttled gaps outside plausible display refresh bounds such as ~2-50 ms /
    20-500 Hz) and take a robust estimate (e.g., median or low percentile over
    valid deltas).
  - Handle **tab backgrounding**: listen to `visibilitychange` (as `#runVisible`
    in `js/watch/src/video/renderer.ts:141-147` already does), abort/ignore
    sampling while hidden so 1 Hz throttled background callbacks never inflate
    the estimate, and re-sample on return to foreground.
  - Handle **variable refresh / display switches**: re-sample on visibility
    changes, canvas changes, and periodic bounded refreshes while actively
    playing so moving between 60 Hz / 120 Hz monitors or VRR ramp-up updates the
    interval cleanly without measuring idle VRR throttling.
  - Handle **fallbacks cleanly**: in workers (`OffscreenCanvas` without `rAF`),
    SSR, or unit tests without `requestAnimationFrame`, fall back to
    `Duration.ZERO` without throwing or hanging.
- **Release video frames early by the measured display lead**:
  - Pass the renderer's measured display lead to `Video.Decoder` via an
    `@internal` signal/hook (cleared on `Renderer.close()`), keeping canvas-free
    `Video.Decoder` consumers at zero lead and requiring no public API change on
    `@moq/watch` or `@moq/video`.
  - Keep `timing: "media"` in `js/watch/src/video/renderer.ts:91` and
    `js/video/src/renderer.ts:224` so playback remains media-clock paced and
    keeps advancing when animation callbacks are throttled.
  - Apply the video track's display lead in `Sync` / `Track.wait`
    (`js/watch/src/sync.ts:479-527`) so video pictures wake early by the
    calibrated display lead while leaving `sync.now()`, `sync.position()`, and
    audio scheduling anchored to presentation time:
    - In `"instant"` mode (`sync.ts:500`), keep returning immediately with no
      lead applied.
    - Account for `Clock.wait`'s existing 5 ms early-wakeup threshold
      (`sync.ts:518`) and calibrate the refresh-interval multiplier (e.g. one
      refresh interval vs compositor scanout pipeline) against real Chromium
      display timing so sound-to-screen skew centers near 0 ms rather than
      overshooting early.
    - Factor the video display lead into `Video.Decoder`'s `TrackDelay`
      (`js/watch/src/video/decoder.ts:346-364`) in `"auto"` mode (analogous to
      audio's `output` latency in `js/watch/src/audio/decoder.ts:328`) so a
      low-jitter or video-only `"auto"` stream holds enough headroom to release
      early without marking frames late, while adding no latency when audio's
      target already exceeds it.
    - Wake parked `Clock.wait` sleepers cleanly if the measured display lead
      changes (via the signal wake list in `Clock.sleep`, `sync.ts:535-549`).

#### 2. `@moq/publish` audio capture latency trace and fix (`js/publish/src/audio/`)

- **Trace the exact capture latency before coding the offset**:
  - Instrument and measure the browser publish path in Chromium (both with
    `sinkId: { type: "none" }` on Linux/Windows and with the default device)
    against a synchronized flash/beep input and/or `MediaStreamTrackProcessor`
    `AudioData.timestamp` vs `VideoFrame` capture timestamps (`processor.ts:57-83`).
  - Break down every contributor to the 15-27 ms late-audio offset *beyond*
    the render callback span (which `Drift.observe`'s window minimum already
    strips in steady state):
    - `MediaStreamTrack.getSettings().latency` (device / track input buffer
      latency where exposed);
    - `MediaStreamAudioSourceNode` -> `AudioWorkletNode` input FIFO buffering
      (and whether initial zero-filled quanta on startup or an anchor on the
      first quantum of a callback burst shift the initial `Stamper` anchor
      before real samples arrive, cf. `capture.ts:250-252`);
    - Any clock-origin or timestamping difference vs `Video.Capture`'s
      `TrackProcessor` / `Epoch.stamp` (`js/publish/src/video/processor.ts:57-83`).
- **Compensate the verified input latency in `js/publish/src/audio/capture.ts`**:
  - Update the capture timestamp calculation (`js/publish/src/audio/capture.ts:259-263`,
    plus `capture-worklet.ts` if audio-thread timing fields or
    `MediaStreamTrackProcessor` cross-checks improve accuracy) to subtract only
    the verified latency beyond the render callback span (input FIFO / track
    capture latency).
  - Do **not** blindly subtract `AudioContext.baseLatency` on every quantum:
    `Drift.observe`'s window minimum already removes the render-callback burst
    span, so subtracting `baseLatency` too would double-count it and stamp
    audio early (by ~43 ms on a 2048-sample PipeWire callback or ~10 ms on the
    silent sink).
  - Guard optional browser latency properties (such as
    `track.getSettings().latency`) against `undefined`, `NaN`, or negative
    values (as `js/watch/src/audio/buffer.ts:32-34` does) so Chromium, Firefox,
    and Safari all degrade cleanly.
  - Preserve existing suspend-jump and stalled-page timeline handling
    (`capture.test.ts:670-899`).
  - Keep `Capture.out.root` as a Web Audio `AudioNode` (`capture.ts:87`) so
    public API and graph tapping stay intact.

### Verification

- **Unit tests (mocked clock and mocked `rAF` / Web Audio, no host-clock sleeps)**:
  - `js/watch/src/video/renderer.test.ts` and `js/watch/src/sync.test.ts`:
    verify display refresh measurement across 60 Hz and 120 Hz `rAF` cadences,
    outlier/jank filtering, `visibilitychange` pause/re-sample on tab
    backgrounding, variable refresh rate updates, zero-lead fallback when `rAF`
    is absent (workers/SSR), `"instant"` mode ignoring lead, `Renderer.close()`
    clearing lead, and `Track.wait` waking early by the measured lead while
    `sync.now()` and audio timing stay unchanged.
  - `js/publish/src/audio/capture.test.ts`: post quanta in callback-sized bursts
    (both ~10 ms silent-sink bursts and 2048-sample / ~43 ms device-callback
    bursts) to verify steady-state timestamps do not double-subtract
    `baseLatency` past what `Drift` already removes, subtract only the verified
    input latency beyond the callback span, handle missing/NaN latency fields
    across browsers, and keep suspend-jump, stalled-page, and graph-swap tests
    passing.
- **Real-surface A/V sync verification**:
  - Run browser-to-browser media QA (`just test media` / `test/interop/clients/js/media.ts`)
    and `just test audio-quality` (verifying `av_lag_ms` budgets hold and
    recording the observed `video_skew_ms` shift).
  - Verify cross-client A/V sync in both directions (Chromium `@moq/watch` <-
    Rust `moq`, Chromium `@moq/publish` -> Rust `moq play`, and Chromium ->
    Chromium) using a flash/beep clip or `moq-dev/bench`'s `moq-js-direct` setup,
    confirming both ends land well inside +/-30 ms (targeting single-digit ms
    median skew) without regressing browser-to-browser sync.
- Run `just check`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#13684](https://github.com/moq-dev/moq/issues/13684)

## Related

- [Confirm audio playout on desktop Safari, a Bluetooth headset, and a finger tap](/quest/parked/audio-playout-quality/safari-bt-native-av.md) - hardware/Safari A/V sync verification
- [moqsrc keeps audio and video in sync through real sinks](/quest/0.24/moqsrc-av-sync.md) - GStreamer A/V sync verification
