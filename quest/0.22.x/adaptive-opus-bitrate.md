# [M] Follow bandwidth grants by default in Opus encoders

## Goal

Make Opus audio encoders in both `@moq/publish` (`js/publish/src/audio/encoder.ts`) and `moq-audio` (`rs/moq-audio/src/encode/capture.rs`) follow the connection's bandwidth allocator grant by default under uplink congestion, using the configured bitrate as the ceiling and clamping down to a 16 kbps floor for voice (and a higher floor for music).

Non-goals: mutating page-wide `navigator.audioSession` on iOS Safari before reproducing on a real iPhone; changing audio track priority or mono bitrate billing (both already verified correct); adding breaking public API changes or wire changes.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14141](https://github.com/moq-dev/moq/issues/14141)):

1. ✅ **Follow bandwidth grants by default in JS and Rust Opus encoders**: use the configured (or default per-channel) bitrate as the ceiling and a 16 kbps floor for voice (higher floor for music), rather than ignoring grants.
2. ✅ **Verified corrections to `#14141`**:
   - Mono microphone capture is already billed per-channel (`OPUS_BITRATE_PER_CHANNEL = 32_000` multiplied by `captured.channelCount` in `js/publish/src/audio/encoder.ts:27, 1687`, so mono defaults to 32 kbps and stereo to 64 kbps).
   - Audio already outranks video on the wire (`PRIORITY.audio = 80` vs `PRIORITY.video = 60` in `js/hang/src/catalog/priority.ts:12-14`).
3. ✅ **Hold iOS Safari `navigator.audioSession`**: do not mutate page-wide `navigator.audioSession` state speculatively until the duplex routing/ducking failure is reproduced on a real iPhone.

### 1. JS Opus encoder grant adaptation (`js/publish/src/audio/encoder.ts`)

- Replace the ignore-grant comment and passive reservation in `js/publish/src/audio/encoder.ts:125-129, 702-718` with reactive grant observation on the bandwidth reservation whenever the active codec is Opus.
- Keep the bandwidth reservation and catalog-advertised bitrate at the configured ceiling (`js/publish/src/audio/encoder.ts:929-933`) so grant dips never republish the catalog or lower the advertised ceiling.
- Derive the live encoder target bitrate by clamping the allocator's grant between the profile floor (`16_000` bps for voice; a higher floor for music/stereo profiles, never exceeding the configured ceiling) and the configured (or default per-channel) bitrate ceiling.
- Apply bitrate updates with hysteresis/rate-limiting so small estimator fluctuations do not churn `AudioEncoder.configure`, and keep `out.stats.bitrate` in sync with the active target.

### 2. Rust Opus encoder grant adaptation (`rs/moq-audio/src/encode/capture.rs`)

- Replace the unused `_reservation` in `publish_capture` / `Driver` (`rs/moq-audio/src/encode/capture.rs:183, 206`) with live grant observation in `Driver::run`, keeping the bandwidth reservation at the configured ceiling.
- For Opus tracks, clamp the allocator's grant between the voice floor (`16_000` bps) / music floor and the configured bitrate ceiling, and retune the live encoder (`Encoder::set_bitrate` at `rs/moq-audio/src/encode/encoder.rs:427`) plus live track bitrate reporting (`self.bitrate` / `report_bitrate`) via an internal helper on `Producer` **without** modifying or committing `config.bitrate` in the catalog (unlike public `Producer::set_bitrate` at `rs/moq-audio/src/encode/producer.rs:585-603`), matching JS (`js/publish/src/audio/encoder.ts:929-933`) so congestion swings do not trigger catalog revisions or lower the advertised bitrate.

### 3. Verification

- Add unit tests in `js/publish/src/audio/encoder.test.ts` and `rs/moq-audio/src/encode/capture.rs` proving:
  - Opus follows bandwidth grants down under congestion by default without exceeding the configured ceiling.
  - Voice stays at or above the 16 kbps floor (and music above its higher floor) even under extreme congestion.
  - Bitrate recovers smoothly back to the configured ceiling when bandwidth returns.
  - Neither JS nor Rust republishes the catalog or lowers the advertised bitrate / bandwidth reservation ceiling during grant-driven retuning.
  - Non-Opus / fixed-rate codecs (e.g. PCM) are unaffected.
- Run `just check`.

Public API: none (additive/behavioral default, no breaking API change). Wire: none.

## Closes

- [#14141](https://github.com/moq-dev/moq/issues/14141)

## Related

- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23/feedback-bitrate-adaptation.md) - feeds sole-viewer feedback caps into the same bandwidth allocator
- [Bounded automatic playback delay in @moq/watch](/quest/0.23/js-watch-bounded-auto-delay.md) - covers `#14141`'s conferencing A/V delay bound
