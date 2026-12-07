# [M] Fix native audio playback acceleration drift and WSOLA splice phase shifts

## Goal

Native audio playback (`moq play` / `moq-audio`) converges onto the shared clock without steady-state acceleration drift, and WSOLA acceleration splices stay phase-aligned on tonal signals without forcing phase jumps.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11019](https://github.com/moq-dev/moq/issues/11019)):
- ✅ Plan in `0.22.x` as a bug fix in shipped native playback (rejected: deferring to `0.22.x-later`; closing).

Implementation guidance:
- Reproduce both symptoms first with `moq play --video off --delay 50ms --metrics` on `test/native-play`:
  1. **Steady-state acceleration drift**: `accelerated` climbs continuously (~10-13 ms per 250 ms, 4-5%) while ring lag stays pinned near 500-1500 frames (~1 device delay). Trace the exact clock/anchoring mismatch across `rs/moq-audio/src/playback/driver.rs:878-880` (`crate::ring::host() + delay`), `rs/moq-audio/src/ring.rs:414-435,788-795`, and playout anchoring (`rs/moq-cli/src/play/media.rs:1392-1451,1752-1782`, or `rs/moq-audio/src/playout/` once [moq-dev/moq#11030](https://github.com/moq-dev/moq/pull/11030) merges) and eliminate the steady-state offset so `accelerated` settles to zero on a healthy stream.
  2. **WSOLA splice phase discontinuity**: `rs/moq-audio/src/stretch.rs:276-283,374-436` constrains acceleration splice lags to `low..=high` with `low = least = hop / 2 = 240` frames (5 ms at 48 kHz). For a 440 Hz tone (period 109.09 frames, integer multiples 218.2 and 327.3), whenever `high < 327`, `[240, high]` contains zero in-phase lags, forcing a phase jump (~70-155 deg) and tripping `test/native-play`'s Goertzel tone judge. Ensure `search()` covers at least a full pitch period (for example lowering `low` below `hop / 2` or widening `high` when buffer room allows) so tonal acceleration splices always find an in-phase lag.
- Coordinate with open PR [moq-dev/moq#11030](https://github.com/moq-dev/moq/pull/11030) (`quest/m3/audio-playout-library.md`) if touching playout anchoring.
- Verify with unit tests in `rs/moq-audio/src/stretch.rs` (440 Hz and low-frequency tonal phase continuity under constrained `high`), a steady-state zero-drift convergence test, and repeated `test/native-play` runs.

Public API: none. Wire: none.

## Closes

- [#11019](https://github.com/moq-dev/moq/issues/11019)

## Related

- [Audio recovery bounds on congestion and native step](/quest/0.22.x-later/audio-recovery-bounds.md) - native Opus `step` 12 s outlier likely shares this root cause
- [Audio playout library](/quest/m3/audio-playout-library.md) - moves `play_audio` from `moq-cli` into `moq-audio::playout`
