# [M] Static Hang catalogs and eager hinted sync.interval in moq-mux and @moq/publish

## Goal

`moq-mux` and `@moq/publish` publish static per-track Hang catalog metadata without continuous runtime estimate republishes (`jitter`, `bitrate`, `delay`, `framerate`), remove the Hang-vs-MSF estimate divergence and `Throttle` machinery, and declare `sync.interval` immediately on initial catalog publish whenever all reserved media tracks supply interval hints (probing only unhinted tracks).

## Plan

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11985](https://github.com/moq-dev/moq/issues/11985)):
- ✅ Split `#11985` into two parallel quests: (1) static Hang catalogs + eager hinted `sync.interval` in `moq-mux` and `@moq/publish` (this quest), and (2) explicit opt-in fallback `Duration` on `moq_hls::export::Config` when `sync.interval` is absent ([Opt-in sync.interval fallback in moq-hls](/quest/0.22.x/hls-fallback-interval.md)) (rejected: keeping live jitter/delay catalog republishes; closing HLS fallback; keeping current behavior).

Verified state on `main`:
- `rs/moq-mux/src/catalog/producer.rs:108-162` maintains `ESTIMATE_WINDOW`, `Throttle`, and `Msf::{hints, declared}` solely because Hang still live-republishes measured `jitter`/`bitrate`/`delay`/`framerate` while MSF already froze hinted values in `#7161`.
- `rs/moq-mux/src/container/producer.rs:541-550` calls `publish_estimate()` on writes, feeding both `member.report(reading.interval)` and `rendition.estimate(reading)` (`rs/moq-mux/src/catalog/tracks.rs:795-823`).
- `rs/moq-mux/src/catalog/interval.rs:44-58` requires `state.measured == true` in `State::ready()` even when every track supplied a hint via `Reserved::with_interval(hint)` (`rs/moq-mux/src/catalog/tracks.rs:492-495`), forcing an extra post-window catalog republish instead of declaring `sync.interval` when the initial reservation gate opens in `Producer::release_reserver` / `flush_if_ready` (`rs/moq-mux/src/catalog/producer.rs:1140-1178`).
- `js/publish/src/order.ts` (`Order`, `Estimator`) and `js/publish/src/{audio,video}/encoder.ts` (`#estimate`) still live-republish measured catalog `delay` on Hang updates.
- `rs/moq-mux/src/error.rs:216-220` (`Error::{JitterDecreased, DelayDecreased}`) enforces monotonic floors on explicit `container::Producer::set`/`modify` calls (`rs/moq-mux/src/catalog/tracks.rs:815-822`, `rs/moq-mux/src/container/producer.rs:571`), and `rs/moq-mux/src/container/producer.rs:578` (`container::Producer::set_bitrate`) is public API under `phase = "additive"`.

Implementation guidance:
- **Stop live estimate republishes in `moq-mux` (`rs/moq-mux/src/catalog/`, `rs/moq-mux/src/container/producer.rs`)**:
  - Publish explicit/hinted per-track metadata (`jitter`, `bitrate`, `delay`, `framerate`) as static catalog config per track; do not continuously republish Hang catalogs from runtime `Estimator` readings. Per the settled maintainer decision to drop live estimate republishes, `delay` is published only when explicitly configured/hinted on the track (unset otherwise, without runtime `Estimator` fallback).
  - Keep one-shot interval probing only for tracks created without `with_interval(hint)` (used to populate `sync.interval` once).
  - Delete `ESTIMATE_WINDOW`, `Throttle`, `Guard::commit_estimate`, and the Hang-vs-MSF estimate divergence (`Msf::hints` / `Hint` workaround) once Hang and MSF both publish static per-track metadata.
  - Respect `phase = "additive"`: keep `Error::{JitterDecreased, DelayDecreased}` live (not deprecated) because explicit `container::Producer::set`/`modify` calls still refuse lowering already-advertised `jitter` or `delay` below what subscribers sized their buffers for. Deprecate `container::Producer::set_bitrate` in `0.22.x` in favor of `container::Producer::modify()` + `Guard::commit()` (now that automatic measurement no longer overwrites explicit bitrate edits; migrate internal callers such as `rs/moq-audio/src/encode/producer.rs:535` and remove in `0.23` under [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md)); check `just api-diff --deny` to verify zero breaking API changes.
- **Eager hinted `sync.interval` on reservation gate open (`rs/moq-mux/src/catalog/interval.rs`, `rs/moq-mux/src/catalog/producer.rs`)**:
  - Declare `sync.interval` eagerly inside `Producer::flush_if_ready` as the initial reservation gate opens (`Gate::Buffering -> Gate::Published`) only across an explicit/multi-track reservation boundary where every registered media track has an interval hint (taking the maximum across all reserved audio and video tracks, never locking on individual `join()` calls before sibling tracks reserve). For callers that reserve tracks sequentially one-by-one without holding an outer reservation (e.g., `rs/libmoq` creating an Opus track with a 100ms hint before reserving a 2s video track, which would otherwise drop `reservers` to 0 after the first track), retain the measured-window wait (or require an explicit track-set boundary) so a first sequential audio track cannot prematurely lock `sync.interval` ahead of a longer sibling video hint.
  - If any reserved media track has no hint, wait to probe that track as today and declare `sync.interval` once all unhinted tracks have measured (or departed). Keep respecting an explicit `catalog.sync.interval` set directly by the publisher.
- **Mirror in `@moq/publish` (`js/publish/src/`)**:
  - Stop live-republishing measured catalog `delay` updates from `js/publish/src/order.ts` (`Order`/`Estimator`) in `js/publish/src/audio/encoder.ts` and `js/publish/src/video/encoder.ts`, deleting unused live-estimate plumbing (and updating/removing the old live-measured `delay` test in `js/publish/src/audio/encoder.test.ts` accordingly; static `delay` comes only from explicit config if set) while keeping `@moq/publish`'s existing eager `sync.interval` behavior (`js/publish/src/broadcast.ts:107-160,340-342`) intact.
  - Run `just api-diff --deny js` to confirm additive-only JS API compatibility.
- **Verification**:
  - Update and add deterministic unit tests in `rs/moq-mux` (verifying: batched all-hinted audio+video tracks declare the largest `sync.interval` in the very first catalog publish with zero follow-up republishes; sequential unbatched reservations such as audio 100ms followed by video 2s do not prematurely lock 100ms; mixed hinted+unhinted tracks probe the unhinted track before declaring; Hang catalogs do not churn on runtime bitrate/jitter/delay/framerate variations) and `js/publish` (verifying no live `delay` catalog republishes).
  - Check downstream callers in `rs/moq-hls`, `rs/moq-cli`, `rs/moq-gst`, `rs/moq-transcode`, `rs/moq-audio`, `rs/moq-video`, `rs/libmoq`, and `rs/moq-ffi` against `just ci`.

Public API: additive/deprecation-only in `moq-mux` (deprecating `container::Producer::set_bitrate` in favor of `modify()` for `0.23` removal, keeping `Error::{JitterDecreased, DelayDecreased}` live for explicit `set`/`modify` monotonicity); no breaking API changes in Rust or `@moq/publish`. Wire: none.

## Related

- [Opt-in sync.interval fallback in moq-hls](/quest/0.22.x/hls-fallback-interval.md) - sibling quest from [#11985](https://github.com/moq-dev/moq/issues/11985) (owns closing the issue)
- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - removes `0.22.x` deprecations in `0.23`
