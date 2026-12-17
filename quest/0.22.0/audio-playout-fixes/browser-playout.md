# [M] Fix browser audio playout correctness, clicks, and clock lifecycle

## Goal

Fix the verified browser audio stall, timestamp, ring-refill, clock, lifecycle,
and audible click/buzz bugs in `@moq/watch` and `@moq/hang`, and enable
zero-click regression checks on controlled JS fixtures. Non-goals: browser
sample-rate conversion and `AudioContext` device-rate setup (already owned by
https://github.com/moq-dev/moq/pull/11914), shared `Sync` clock rules (in
`/quest/0.22.0/audio-playout-fixes/sync-clock.md`), or speculative PLC /
comfort-noise shaping before listening.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` + `/quest-advice`):
- ✅ Merge browser correctness and click/buzz fixes into one coordinated
  workstream and leave browser sample-rate conversion (`Browser.Resampler`,
  `Browser.remix`, device-rate `AudioContext` at `decoder.ts:433, 1137-1149`)
  to open PR https://github.com/moq-dev/moq/pull/11914 (rejected: duplicating
  `#11914`'s resampler in a competing quest).
- ✅ Keep documented fatal WebCodecs `AudioDecoder` callback behavior
  (`doc/lib/js/watch.md:63-66`, `decoder.test.ts:1605+`) rather than guessing
  error recoverability or matching on errors (`AGENTS.md`).

Fixes and tests:

- **Separate arrival observation from playback deadlines (`js/watch/src/audio/decoder.ts:404-409`, `js/watch/src/audio/buffer.ts:14`, `js/hang/src/container/consumer.ts:585-610, 769-838`):**
  - Stop passing `max: delay + 2s` to playback `Container.Consumer` while preserving the wider estimator observation window, join warmup, buffered lookahead, late reorder recovery, and declared tails.
  - Remove permanent `+ warmup` inflation on `#readMaxDelay` mid-stream, and tighten missing-group waiting when newer groups are queued and the playhead reaches the gap.
  - Exercise an open group whose successor arrives and then also stops (`consumer.ts:585-610, 769-838` checks staleness on decoded arrivals, so reducing `max` alone cannot guarantee progress).
- **Chrome `AudioDecoder` timestamp discontinuities (`decoder.ts:921-976`, `consumer.ts:1030, 1070`):**
  - Restart `AudioDecoder` across unmarked forward jumps or skipped groups only when there is an actual media timestamp discontinuity beyond the existing contiguity tolerance, preserving continuous timestamp-keyed `Track.Producer.writeFrame` streams and documented fatal callback behavior.
- **Ring outage refill, clock robustness, & lifecycle (`ring-buffer.ts`, `buffer.ts`, `decoder.ts`, `consumer.ts`):**
  - Re-anchor an empty/stalled ring onto the arriving frame after a gap instead of zero-filling up to ~980 ms of invented silence (`ring-buffer.ts:264-280`).
  - Subtract full `#output` (`baseLatency + outputLatency`) in `AudioBuffer.held(delay)` (`buffer.ts:456-483`), add a `currentTime - (baseLatency + outputLatency)` fallback when `getOutputTimestamp()` returns zero/unavailable, bound `#rendered`, and harden `JUMP`/offset smoothing for 10–23 ms hardware callbacks (`buffer.ts:23-27, 471-530`).
  - Pause decode / prevent `#decodeBuffered` leak and worklet flooding while `AudioContext.state !== "running"` (`buffer.ts:264`, `decoder.ts:502-506`), and respect `decodeQueueSize` during backlog bursts.
  - Guard negative/NaN `outputLatency`/`baseLatency`, negative sample indices (Euclidean modulo; no negative `Duration.micros()`), `sample.numberOfChannels < ring.channels`, stale `#padding` when clock becomes `undefined`, `AudioBuffer.next()` overflow across >1 s declared silences, `#observing` `backlog()` drop reporting (`consumer.ts:438`), `doc/concept/audio-jitter/reference.ts:131, 256` pre-first-observation `backlog()` parity, and fixed `delay <= maxAge` validation.
- **Clicks, 375 Hz comfort-noise buzz, & causal de-click ramps (`renderer.ts`, `render-worklet.ts`, `ring-buffer.ts`, `emitter.ts`):**
  - Fix the 375 Hz periodic modulation buzz in mid-buffer comfort noise (`Renderer.shape` in `renderer.ts`, the per-quantum step the worklet and replays share), measure `comfort.played()` before `fadeIn()`, and remove `console.debug()` from `AudioWorkletProcessor.process()` (`render-worklet.ts`).
  - Fix `emitter.ts:76-103` mute/pause click using a short causal ramp before disconnect (do **not** keep muted audio audible for the full 200 ms volume ramp).
  - Add short causal rate-scaled de-click ramps/crossfades on skips, clock-lead pads, zero-filled holes, rendition `truncate()`, and exact 128-sample-aligned underruns (48 kHz AAC-LC and paired 20 ms Opus). Carry hole boundaries through rendering so `Stretch` history and `ComfortNoise` exclude them.
  - Enable zero-click assertions on controlled JS fixtures using the detector in `test/audio-quality/clients/js/src/clicks.ts`: flip each `test.failing` in `src/playout.test.ts` (unfaded start, missing frame inside a group, mid-buffer comfort-noise buzz) and `src/emitter.test.ts` (mute and pause disconnect) to a plain assertion as its fix lands, and budget the `clicks` and `buzz_ms` metrics where they reach zero.

Public API: none. Wire: none.

## Related

- [Fix shared sync clock deadband, underflow clamping, and active-audio rise easing](/quest/0.22.0/audio-playout-fixes/sync-clock.md) - shared `Sync` clock rules
- [Verify Safari/iOS resampling, Bluetooth transitions, and native A/V lip sync](/quest/0.22.x/audio-playout-quality/safari-bt-native-av.md) - verifies PR #11914 resampling and these fixes on Safari/iOS
