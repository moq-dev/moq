# [S] Normalize input-rate OpusHead pre-skip in @moq/publish when impulse probe proves rate-scaling mismatch

## Goal

`@moq/publish` (`js/publish/src/audio/encoder.ts`) normalizes Chromium's input-rate `OpusHead` pre-skip to RFC 7845 48 kHz units when the impulse probe proves a rate-scaling mismatch across supported Opus sample rates, while still rejecting genuinely wrong pre-skip metadata.

Non-goals: fixing unrelated Chromium Interop failures (`JavaScript peers`, `Stream credit in browsers`) or changing `@moq/watch` decoder pre-skip trimming.

## Plan

Decided 2026-12-13 (maintainer, `/quest-plan`): ✅ keep the strict RFC 7845 48 kHz pre-skip check in `probe()` and normalize `emitted` only when the encoder declares pre-skip in input-rate samples matching the impulse probe (rejected: dropping the pre-skip assertion or passing input-rate pre-skip through unnormalized).

Caused by [moq-dev/moq#10991](https://github.com/moq-dev/moq/pull/10991) (`fix(publish): stamp WebCodecs audio by its measured encoder priming`), which exposed Chromium's `AudioEncoder` writing `OPUS_GET_LOOKAHEAD` at the configured input sample rate instead of 48 kHz into `OpusHead`. During the 48 → 24 kHz audio transition, Chromium declares `pre_skip = 156` (6.5 ms at 24 kHz) while the impulse probe measures 312 samples at 48 kHz, failing both Nightly `Media (firefox player)` (release-check suite) and Chromium Interop `Media output and lifecycle` with `the opus encoder declares a pre-skip of 156 but delays by 312 (48 kHz samples)`.

Implementation guidance:
- In `probe()` (`js/publish/src/audio/encoder.ts`), when `Math.abs(declared - preSkip) > Catalog.Opus.DEFAULT_SAMPLE_RATE / rate`, check whether `rate !== Catalog.Opus.DEFAULT_SAMPLE_RATE` and `declared` matches the measured delay in input-rate samples (`Math.abs(declared - Math.round(delay * rate)) <= 1`).
- If it matches, rewrite bytes 10..12 (`pre_skip`, little-endian u16) of a copy of `emitted` to the scaled 48 kHz value (`Math.round((declared * Catalog.Opus.DEFAULT_SAMPLE_RATE) / rate)`, bounds-checked to `<= 0xffff`) so the catalog carries RFC 7845-compliant 48 kHz pre-skip for `@moq/watch`, Firefox, FFmpeg, and `moq-audio`. Otherwise keep throwing the mismatch error.
- Add unit tests in `js/publish/src/audio/encoder.test.ts` covering impulse alignment and normalization across supported Opus sample rates (`8000`, `12000`, `16000`, `24000`, `48000`), verifying that an input-rate pre-skip at non-48 kHz rates is rewritten to 48 kHz units while genuinely wrong pre-skip values (including wrong values at 48 kHz or off-by-more-than-1-sample values at 24 kHz) are still rejected.
- Verify the 48 → 24 kHz browser media test passes (`just test media`).

Public API: none. Wire: none.

## Related

- [Interop passes on main](/quest/0.22.0/interop-green/README.md) - Chromium Interop `Media output and lifecycle` hits the same failure
