# [M] Compensate steady-state inter-track arrival offset in Sync

## Goal

Prevent enabling an earlier-arriving audio track from shrinking video's
effective jitter buffer by `L_video - L_audio` when a publisher omits or
under-reports `catalog.video.delay`, across both JS (`js/watch/src/sync.ts`)
and Rust (`rs/moq-mux/src/sync.rs`), specified in
`doc/concept/audio-jitter.md` and `doc/concept/audio-jitter/clock/corpus.json`.

Non-goals: compensating transient network jitter spikes (per-track NetEQ owns
those), inflating `follow()`'s `network` step deadband, re-introducing dynamic
publisher catalog `delay` republishes (rejected by
[static-hang-catalog-interval.md](/quest/0.22.x/static-hang-catalog-interval.md)),
or changing wire formats / public APIs.

## Plan

Why this happens:
- In both `js/watch/src/sync.ts` and `rs/moq-mux/src/sync.rs`, every track calls
  `received(timestamp, arrival)` on the shared `Sync`, and whichever track
  arrives earliest relative to PTS owns `reference = min(arrival - timestamp)`.
- Audio encodes in ~10–20 ms while video hardware/software encoding + B-frame
  reordering + packetization routinely trails by 30–100 ms.
- When video plays alone, video owns `reference` and gets its full jitter
  budget. Once audio is enabled, audio steals `reference` (`reference` shifts
  earlier by `L_video - L_audio`). Per-track NetEQ cancels constant offsets, so
  unless the publisher advertised an accurate `catalog.video.delay`, every
  video frame arrives `L_video - L_audio` closer to (or past) its deadline and
  stutters/drops.
- Receiver-side measurement avoids reversing static Hang catalogs
  ([Static Hang catalogs](/quest/0.22.x/static-hang-catalog-interval.md)), which
  intentionally stop dynamic runtime catalog `delay` republishes.

Changes:
- Both `Sync` implementations already track per-track `part.anchor` and a
  `FOLLOW` window (`part.window.least`). The steady-state inter-track arrival
  offset for any non-owner track is directly observable as
  `observed = max(0, part.anchor - reference)`.
- Measure steady-state `observed` over the `FOLLOW` window (ignoring startup
  bursts and transient stalls, and updating smoothly if pipeline latency
  changes), and fold `max(0, observed - declared_extra)` into that track's
  `extra` delay (never into `network`, so `follow()`'s half-network deadband
  stays tight and publisher-declared `catalog.video.delay` is never
  double-counted).
- Guard fixed-delay and `"instant"` modes so explicit fixed targets remain
  unmodified.
- Update `doc/concept/audio-jitter.md` and add shared JS/Rust conformance
  vectors in `doc/concept/audio-jitter/clock/corpus.json` covering unadvertised
  50 ms and 100 ms video pipeline offsets with simultaneous audio (and verify
  no double-counting when `catalog.video.delay` is already declared).

Public API: none. Wire: none.

## Required

- [Fix shared sync clock deadband, underflow clamping, and active-audio rise easing](/quest/0.22.0/audio-playout-fixes/sync-clock.md) - builds on `Delay { network, extra }` and `follow()`

## Related

- [Static Hang catalogs and eager hinted sync.interval](/quest/0.22.x/static-hang-catalog-interval.md) - removes runtime catalog `delay` republishes, making unadvertised video pipeline offsets common
