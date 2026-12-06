# [S] Apply @moq/watch MSF rendition validation in moq-mux

## Goal

Make `rs/moq-mux`'s MSF catalog converter reject the same invalid rendition fields that `js/watch/src/msf.ts` rejects (zero `width`, `height`, `samplerate`, or `channel_config`, and negative or non-finite `framerate`), failing the whole catalog in both Rust and JS, with tests covering every rejected field and zero `framerate` (treated as absent).

Non-goals: changing MSF wire schema, changing valid catalog output, or silently dropping malformed renditions.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10762](https://github.com/moq-dev/moq/issues/10762)): ✅ fail the whole catalog on invalid MSF rendition fields in both `moq-mux` and `@moq/watch` (rejected: dropping only the invalid rendition in both implementations). This matches `js/watch/src/msf.ts` today ([moq-dev/moq#10579](https://github.com/moq-dev/moq/pull/10579)), `moq-mux`'s existing codec/CMAF errors, and fail-loud hostile-input handling.

Guidance:

- Check `js/watch/src/msf.ts` (`frameRate` and `positive`) against `rs/moq-mux/src/catalog/msf/consumer.rs:316-360`:
  - Video: reject `width == Some(0)`, `height == Some(0)`, and `framerate` that is negative or non-finite (`!f.is_finite()`); treat `framerate == Some(0.0)` as `None` (no hint, matching `js/watch/src/msf.ts:72`).
  - Audio: reject `samplerate == Some(0)` and `channel_config` parsing to `0` (as well as derived zero sample rate or channel count if init parsing yields zero). Check `jitter`/`delay` parity with `js/watch/src/msf.ts` while there.
- Add typed error variant(s) or reuse existing `moq-mux` MSF catalog error types cleanly without breaking public API (`moq_mux::Error` is `#[non_exhaustive]` or check whether an existing variant fits).
- Add unit tests in `rs/moq-mux/src/catalog/msf/consumer.rs` covering every JSON-reachable invalid field (zero `width`, `height`, `samplerate`, `channel_config`, and negative `framerate`) plus zero `framerate` treated as absent, and verify `js/watch/src/msf.test.ts` covers the same JSON-reachable matrix so Rust and JS cannot diverge (keep the `is_finite()` guard in code without requiring synthetic `NaN`/`Infinity` JSON tests).

Public API: none (internal validation hardening; verify `moq_mux::Error` exhaustiveness before adding any new variant). Wire: none.

## Closes

- [#10762](https://github.com/moq-dev/moq/issues/10762)
