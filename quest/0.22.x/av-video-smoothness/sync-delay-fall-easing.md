# [S] Ease presentation delay decreases in browser Sync

## Goal

Smooth video frame pacing when `Sync` playout delay drops (e.g., 20 ms NetEQ
bucket decays or 5 s `Peak(outputLatency)` expirations) in `@moq/watch`
(`js/watch/src/sync.ts`), preventing parked video frames from releasing in a
burst on the same tick.

Non-goals:
- Delaying audio deadlines (`Sync.position()`), subscription budgets, or buffer
  sizing (those continue to follow the target immediately).
- Native Rust video-only easing in `moq_mux::sync` (explicitly deferred by
  [sync-clock.md](/quest/0.22.0/audio-playout-fixes/sync-clock.md) until
  [safari-bt-native-av.md](/quest/0.22.x/audio-playout-quality/safari-bt-native-av.md)
  measurements show a need, and requires splitting audio vs video `due` APIs).
- Changing fixed-delay or `"instant"` mode, or breaking public APIs / wire
  formats.

## Plan

Today in `js/watch/src/sync.ts`, `setDelay()` eases `"auto"` target *rises* at
`1 - CAP` (`0.9x`), but snaps every *decrease* (`gap < 0`) immediately to
`"steady"`. When NetEQ decays a 20 ms bucket or a 5 s `Peak(outputLatency)`
expires, parked video frames whose deadlines fall in the drop window all
release on the same tick, causing a visible micro-jump / burst dump.

Changes:
- **JS `Sync` (`js/watch/src/sync.ts`):**
  - Extend `#pacing` to ease bounded decreases (`gap < 0`) at `1 + CAP`
    (`1.1x`) up to the same active-audio stretch bound used for rises (snapping
    immediately on larger jumps, fixed-delay switches, or `"instant"`).
  - Compute `wait()`'s deadline symmetrically across the bend for decreasing
    presentation delay (the piecewise `1 + CAP` line until it reaches the lower
    target, then `1x`).
  - Document the symmetric browser presentation fall easing in
    `doc/concept/audio-jitter.md` alongside the existing browser rise easing.
  - Add unit tests in `js/watch/src/sync.test.ts` verifying 20–80 ms NetEQ
    decays release parked frames smoothly at `1.1x` without burst dumps, and
    verify `video_cadence_ms` / `video_bursts` on `av-wifi` once
    https://github.com/moq-dev/moq/pull/12623 lands.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#12623](https://github.com/moq-dev/moq/pull/12623) merges (`video_cadence_ms`, `video_bursts`, and `av-wifi` verification harness); check `gh pr view 12623 --repo moq-dev/moq --json state`

## Required

- [Fix shared sync clock deadband, underflow clamping, and active-audio rise easing](/quest/0.22.0/audio-playout-fixes/sync-clock.md) - builds on `Delay { network, extra }` and active-audio rise easing

## Related

- [Verify Safari/iOS resampling, Bluetooth transitions, and native A/V lip sync](/quest/0.22.x/audio-playout-quality/safari-bt-native-av.md) - measures whether native Rust video easing is needed later
