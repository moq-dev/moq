# [M] Native video delay target estimation in moq-video

## Goal

Share the jitter target estimator with `moq-video` (kept `#[doc(hidden)] pub` inside `moq-mux`) so native video tracks estimate their own delay target by default (`moq_video::decode::Options::estimate = true`, driving `moq-mux`'s `Sync` and removing `moq play`'s 100 ms `AUTO_VIDEO_DELAY` fallback and `#11030`'s doc caveat) on parity with `@moq/watch`, without breaking existing APIs or changing wire formats.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11072](https://github.com/moq-dev/moq/issues/11072) (requested on [moq-dev/moq#11030](https://github.com/moq-dev/moq/pull/11030) to match browser video parity and remove its doc caveat). Placed in `0.22.x-later` as Wave 2 additive media quality.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11072](https://github.com/moq-dev/moq/issues/11072)):
- ✅ `moq_video::decode::Options::estimate` defaults to `true` (mirroring `moq-audio` and `@moq/watch`) and the shared jitter estimator moves into `moq-mux` as `#[doc(hidden)] pub` internal rather than a public `moq_mux::jitter` API (rejected: defaulting `estimate` to `false`; exposing a permanent public `moq_mux::jitter` API).

Verified state on `main`:
- `rs/moq-cli/src/play/args.rs:14-16, 140-142` hardcodes `AUTO_VIDEO_DELAY = Duration::from_millis(100)` because `moq-video` has no estimator.
- `rs/moq-audio/src/lib.rs:71` keeps `mod jitter` private to `moq-audio`, while `rs/moq-mux/src/sync.rs:134-144, 335-341` already accepts per-track `Track::set_target(Duration)` for both `Kind::Audio` and `Kind::Video`.
- `rs/moq-video/src/decode/consumer.rs:89-107, 144-160`: `Options` is `#[non_exhaustive]` and currently lacks `estimate: bool`, and `Consumer` lacks `delay(&self) -> Duration`.
- `js/watch/src/video/decoder.ts:167, 201-208, 224` already measures browser video arrival jitter and drives `sync.track({ target, startup })`.

Implementation guidance:
- Move the jitter `Target` estimator out of `rs/moq-audio/src/jitter.rs` into a `#[doc(hidden)] pub` module in `rs/moq-mux` shared by `moq-audio` and `moq-video`.
- Add `pub estimate: bool` (defaulting to `true`) on `moq_video::decode::Options` and `pub fn delay(&self) -> Duration` on `moq_video::decode::Consumer`, feeding the video track's estimated target into `moq-mux`'s `Sync` just as `moq-audio` and `@moq/watch` do.
- Remove `AUTO_VIDEO_DELAY` in `rs/moq-cli/src/play/args.rs` and drop the video-estimator caveat in `doc/concept/audio-jitter.md` added by `#11030`.
- Add unit tests in `moq-video` verifying video-only jitter estimation adapts `Consumer::delay()` and `Sync` under variable arrival jitter, and run `just api-diff --deny` to confirm additive-only API impact.

Public API: additive `Options::estimate` field on `#[non_exhaustive]` `moq_video::decode::Options` and `Consumer::delay(&self) -> Duration`. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#11030](https://github.com/moq-dev/moq/pull/11030) (`quest/m3/audio-playout-library.md`) merges to `main` so `doc/concept/audio-jitter.md` and `moq-audio` playout layout do not collide. Check with `gh pr view 11030 -R moq-dev/moq --json state` (`MERGED`).

## Closes

- [#11072](https://github.com/moq-dev/moq/issues/11072)
