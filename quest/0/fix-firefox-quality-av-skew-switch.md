# [S] Fix Firefox quality A/V skew regression after audio rendition switch

## Goal

Diagnose and fix the Nightly `Media (Firefox player and publisher)` failure ([#14947](https://github.com/moq-dev/moq/issues/14947)) where `firefox: native publisher: opus + AAC (20s)` fails `quality A/V skew: after audio rendition switch: 71/81 canonical A/V skew samples agreed with output` (`test/interop/clients/js/media.ts:835-839`) at its root cause, without relaxing the `AGREEMENT` or `MAX_SKEW_STEPS` thresholds.

Non-goals: loosening Firefox interop assertions, adding retries or warm-up sleeps, or changing `PlayerQuality`'s public schema.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` 24h PR audit):
- ✅ Track the Firefox Nightly `quality A/V skew` regression as a `quest/0/` release blocker (introduced alongside [#14814](https://github.com/moq-dev/moq/pull/14814) and [#14891](https://github.com/moq-dev/moq/pull/14891)).

### Evidence

- Nightly run [52552891936](https://github.com/moq-dev/moq/actions/runs/52552891936) (`Media (Firefox player and publisher)`):
  - `FAIL firefox: native publisher: opus + AAC (20s)`
  - `FAIL quality A/V skew: after audio rendition switch: 71/81 canonical A/V skew samples agreed with output`
- `test/interop/clients/js/media.ts:833-839` checks that `player.out.quality`'s `avSkewMs` (added in `#14814`, `js/watch/src/quality.ts`) agrees with the measured audio/video tone-bar output skew within `MAX_SKEW_STEPS * Pattern.STEP_MS` for at least `AGREEMENT` of samples after switching audio renditions (Opus <-> AAC; also touched by `#14891`'s audio switch clock/buffer handling in `js/watch/src/audio/decoder.ts` and `js/watch/src/sync.ts`).

### Steps

1. **Reproduce in Firefox:**
   - Run the Firefox media interop lane (`just test media` scoped to `firefox: native publisher: opus + AAC`) and inspect the 10 disagreeing samples (`quality` vs `output` skew values and timestamps relative to the Opus <-> AAC switch).
2. **Isolate and fix the root cause:**
   - Determine whether `js/watch/src/quality.ts` misreports `avSkewMs` during/after an audio rendition switch (e.g., stale audio timestamp/reference across decoder swap, uncompensated Firefox `AudioContext.outputLatency`, or transient held playhead) OR whether `js/watch/src/audio/decoder.ts` / `js/watch/src/sync.ts` (`#14891`) introduces a transient skew discrepancy across the Opus <-> AAC switch on Firefox.
   - Fix the underlying measurement or sync transition and add a deterministic virtual-clock unit test in `js/watch/src/quality.test.ts` (and/or `js/watch/src/delayed-audio.test.ts`) that fails without the fix.
3. **Verify:**
   - Run `just js fast watch`, the Firefox `opus + AAC` media interop case repeatedly without relaxing assertions, `just check`, and `just ci`.

Public API: none. Wire: none.

## Related

- [#14947](https://github.com/moq-dev/moq/issues/14947) - Nightly `Media (Firefox player and publisher)` failure
- [Verify audio quality CI budgets and Firefox/WebKit lanes](/quest/0.24/audio-quality-firefox.md) - broader Firefox audio-quality work in `0.24`

## Hosts

- linux - Firefox browser media interop runs on Linux
