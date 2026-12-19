# [M] Watch thumbnail previews and hover playback

## Goal

JS viewers (`@moq/hang`, `@moq/watch`) can discover and fetch stills from a broadcast's `thumbnail` catalog section without subscribing to full video (supporting both idle live previews and time-ranged reads for DVR skimming, leaving broadcasts without thumbnails untouched), and `demo/web` demonstrates visible-only thumbnail previews with muted video playback on hover or keyboard focus that releases playback and restores the still on leave.

## Plan

Restored 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ keep `hang::catalog::Thumbnail`, `hang::thumbnail::Consumer`, and `moq_video::thumbnail` on `main` for `kixel.ai`, and revert the half-baked JS preview surface from [moq-dev/moq#12268](https://github.com/moq-dev/moq/pull/12268) back here to land alongside stock thumbnail publishers with a cleaner API (rejected: keeping `#12268`'s JS surface before publishers exist; reverting Rust catalog/video thumbnails too).

Design requirements when re-landing (fixing the flaws caught in `#12268`):
- **`@moq/watch` `Thumbnail.Source` follows `@moq/watch`'s `Source` contract**: separate pure catalog selection (`out: { available, catalog, config, track, error? }`, matching `Audio.Source`, `Video.Source`, and `Text.Source`) from network subscription and `Blob` decoding, surface read errors via an `error` signal instead of swallowing them with `console.warn`, and expose named `{ track, config }` instead of a raw `[string, ThumbnailConfig]` tuple.
- **`@moq/hang` `Thumbnail.Consumer` supports both live latest stills and DVR time-ranged reads** (as noted in `/quest/0.22.x/watch-playback-speed.md`), rather than only a live-only `latest()` wrapper.
- **Web viewer demo (`demo/web/src/watch.html`, `demo/web/src/index.ts`)**: keep `#12268`'s visible-only fetching (`IntersectionObserver`), muted hover/focus playback, and still refresh on leave.
- **Verification**: verify Rust and JS agree on catalog thumbnail discovery and snapshot reads (including absent previews and DVR time ranges), plus tests for visible-only fetching and hover/focus playback start and release.

Public API: additive thumbnail reader/preview support in `@moq/hang` and `@moq/watch`. Wire: none (uses the `thumbnail` catalog section).

## Required

- [Fix thumbnail refresh thread spawn and revert half-baked JS thumbnail preview](/quest/0.22.0/cleanup-thumbnails.md) - reverts `#12268`'s JS surface ahead of the next patch cut
- [Publish thumbnails from @moq/publish and moq CLI](/quest/0.22.x/publish-thumbnails.md) - stock publishers emit catalog `thumbnail` renditions so previews work out of the box

## Related

- [Try and promote watch demo thumbnail previews](/quest/0.22.x/try-watch-thumbnails.md) - end-to-end trial once publishers and previews land
