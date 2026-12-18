# [M] Eliminate multi-frame audio silence gaps across track switches in @moq/watch

## Goal

Root-cause and eliminate the multi-frame silence gaps across audio track switches (channel-count, sample-rate, and rendition changes) in `@moq/watch` so `just test media` and Nightly's `Media (Firefox player and publisher)` lane pass the one-frame audio-gap check reliably.

Non-goals: loosening the one-frame silence bound to hide real gaps, or duplicating the non-resampler playout fixes tracked in `/quest/0.22.0/audio-playout-fixes/browser-playout.md`.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12273](https://github.com/moq-dev/moq/issues/12273). Placed in `0` as an active red Nightly release check (`Media (Firefox player and publisher)` is a release-check member in [release-checks.md](/quest/0.22.0/ci/release-checks.md), referenced in [nightly/README.md](/quest/0.22.0/ci/nightly/README.md)), standalone from `/quest/0.22.0/audio-playout-fixes/browser-playout.md` which explicitly excludes #11914's resample/remix path.

Verified symptoms and culprit:
- **Channel-count switch (unloaded Nightly, culprit [moq-dev/moq#11914](https://github.com/moq-dev/moq/pull/11914), `f50977bf9d`, `Audio track changes are gapless`)**: Nightly run `49861876376` (`5408ebc82e`, `Media (Firefox player and publisher)`, Firefox publisher -> Chromium player) failed `audio channel-count change: 20.317 ms of silence exceeds one frame (20ms)` (7 fully silent 128-sample blocks at 44.1 kHz); Chromium publisher -> Firefox player measured 13.33 ms on the same `audio/1` -> `audio/2` switch while other transitions measured 0 ms.
- **Sample-rate change and rendition switch (loaded Linux host)**: `just test media` intermittently failed `audio sample-rate change` (43.5–84 ms of silence vs 20 ms frame) and `chromium: native publisher: opus + AAC` `audio rendition switch` (69.7–304.8 ms vs 21.3 ms frame).

Guidance:

1. Reproduce the channel-count switch silence gap locally with `just test media` and trace `js/watch/src/audio/decoder.ts`, `buffer.ts`, `ring-buffer.ts`, and `js/browser/src/{channels,resampler}.ts` (introduced/modified in [moq-dev/moq#11914](https://github.com/moq-dev/moq/pull/11914)) alongside `test/interop/clients/js/media.ts` (`followAudio` + `gap-worklet.js`).
2. Identify why the `audio/1` -> `audio/2` channel-count handoff drops ~13–20 ms of audio (and why sample-rate / Opus<->AAC rendition handoffs open wider gaps under CPU contention), such as decoder reconfiguration latency, resampler/remix flush or priming alignment, or ring-buffer handoff timing, and fix the handoff so playout remains continuous within one frame across all three switch types.
3. Add deterministic unit/playout tests in `js/watch/src/audio/decoder.test.ts` (under mocked clock) covering channel-count, sample-rate, and Opus<->AAC rendition switches asserting zero multi-frame silence gaps, and verify `just test media` passes across Chromium and Firefox publishers/players.
4. Once fixed and verified green, remove the `#12273` entry from `/quest/0.22.0/ci/nightly/README.md` if still listed.

Public API: none. Wire: none.

## Related

- [Fix browser audio playout correctness, clicks, and clock lifecycle](/quest/0.22.0/audio-playout-fixes/browser-playout.md) - excludes #11914's resample/remix path
- [Nightly failures](/quest/0.22.0/ci/nightly/README.md) - tracks the red `Media (Firefox player and publisher)` lane

## Closes

- [#12273](https://github.com/moq-dev/moq/issues/12273)
