# [M] Verify Safari/iOS resampling, Bluetooth transitions, and native A/V lip sync

## Goal

Verify the highest-risk real-world playback paths for `hang.live`, `studio`,
and `moq.pro`: Safari/macOS (and a physical iOS check) exercising PR #11914's
browser sample-rate conversion (`Browser.Resampler`/`Browser.remix`),
Bluetooth A2DP 200–300 ms output-latency transitions (cold unmute and
active-audio steps) in browser and native, and native `moq play` A/V lip sync.
Non-goals: duplicating PR #11914's resampler implementation, broader Firefox /
WASAPI / soak matrix (staged in `hardware-and-soak.md`), or breaking API/wire
changes.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` + `/quest-advice`): ✅ prioritize
Safari/iOS, Bluetooth transitions, and native A/V right after the `0.22.0`
playout fixes and PR https://github.com/moq-dev/moq/pull/11914, ahead of the
broader Firefox/hardware/soak matrix (rejected: bundling everything into one
large quest or duplicating PR #11914's resampler).

Coverage to add:

- **Safari & physical iOS verification (building on `/quest/0.22.0/macos-browser-lane.md` and PR #11914):**
  - Extend the macOS browser lane with Safari + branded Chrome audio playout checks verifying actual decoded rate, pitch, accumulated duration, resampler filter tail, channel count changes, `getOutputTimestamp()` / `outputLatency`, and user-gesture unlock preservation on 44.1 kHz AAC and 48 kHz Opus.
  - Record a physical iOS check (attached iPhone on `mini` or maintainer verification) before claiming iOS 44.1 kHz AAC pitch/gesture handling fixed.
- **Bluetooth `output_latency` transitions (browser + native):**
  - Test 200–300 ms A2DP latency on cold unmute (verifying no `#11827` video freeze) and active-audio device-latency vs network-rise steps (verifying speaker-vs-video skew and step-deadband anchor tracking in both JS and Rust).
- **Native A/V lip sync (`test/audio-quality/`):**
  - Add a native `moq play` row with both audio and video enabled (today native `audio-quality` runs `--video off` only) verifying audio-vs-video presentation skew under steady and bufferbloat profiles.

Public API: none. Wire: none.

## Hosts

- macos - Safari browser checks and physical iOS verification

## Waiting

- moq-dev/moq: [moq-dev/moq#11914](https://github.com/moq-dev/moq/pull/11914) merges (`Browser.Resampler` / `Browser.remix`); check `gh pr view 11914 --repo moq-dev/moq --json state`

## Required

- [A nightly macOS lane runs the browser tests in Chrome and Safari](/quest/0.22.0/macos-browser-lane.md) - macOS Safari/Chrome runner setup this extends
- [Fix shared sync clock deadband, underflow clamping, and active-audio rise easing](/quest/0.22.0/audio-playout-fixes/sync-clock.md) - shared deadband and active-audio rise rules verified here
- [Fix browser audio playout correctness, clicks, and clock lifecycle](/quest/0.22.0/audio-playout-fixes/browser-playout.md) - browser fixes verified on Safari
- [Fix native Rust audio ring, resampler, clicks, backlog, and device bugs](/quest/0.22.0/audio-playout-fixes/native-playout.md) - native resampler and timestamp fixes verified here

## Related

- [Enforce the A/V bufferbloat budgets and the native pulse rows](/quest/0.22.0/audio-bufferbloat-av.md) - existing Chromium A/V and native Pulse budgets
- [Expand audio verification to Firefox QUIC, desktop backends, and soak/failover profiles](/quest/0.22.x/audio-playout-quality/hardware-and-soak.md) - stage 2 platform and soak expansion
