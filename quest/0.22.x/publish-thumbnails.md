# [M] Publish thumbnails from @moq/publish and moq CLI

## Goal

`@moq/publish` (camera and screen sources) and `moq` CLI publish paths that already capture or decode video publish an on-demand catalog `thumbnail` rendition by default (opt-out, JPEG ~320px preserving aspect ratio, ~5 s interval) with zero encode cost unless a viewer subscribes, so `watch.html` and `@moq/watch` viewers show still previews without pulling live video.

Non-goals: decoding keyframes in passthrough `moq import` container formats (`fmp4`, `mp4`, `ts`, `flv`, `h264`).

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12290](https://github.com/moq-dev/moq/issues/12290)):
- ✅ Plan `@moq/publish` (camera and screen) plus `moq` CLI publish paths that already hold raw/decoded video frames (`import capture` and `transcode`) (rejected: `@moq/publish`-only, adding keyframe decoding to passthrough `moq import`, Close).
- ✅ On by default (opt-out, e.g. `thumbnail: false` / `--no-thumbnail`), on-demand JPEG (~320px preserving aspect ratio, ~5 s interval) with zero encode cost unless a viewer subscribes (rejected: opt-in).

`rs/moq-video/src/thumbnail.rs` already implements `moq_video::thumbnail::Producer` and `rs/hang/src/thumbnail.rs` implements `hang::thumbnail::Consumer`. The `#12268` JS preview surface (`@moq/hang` `Thumbnail.Consumer`, `@moq/watch` `Thumbnail`, and `watch.html` idle stills) is reverted by [cleanup-thumbnails](/quest/0.22.0/cleanup-thumbnails.md) and re-landed by [watch-thumbnail-preview](/quest/0.22.x/watch-thumbnail-preview.md), which requires this quest first.

Implementation guidance:
- **`@moq/publish` (`js/publish/src/`)**:
  - Publish an on-demand catalog `thumbnail` rendition for camera and screen sources (`js/publish/src/video/`, `js/publish/src/broadcast.ts`), enabled by default with an additive opt-out (`thumbnail: false` on broadcast/video options).
  - Encode JPEG stills (~320px max dimension preserving aspect ratio, ~5 s minimum interval) from the latest `VideoFrame` only while the thumbnail track has an active subscriber (zero canvas/encode work when unsubscribed).
  - Wire through `publish.html` so it publishes the catalog `thumbnail` track by default (verifying catalog/track publication directly in tests or via `hang::thumbnail::Consumer`; `watch.html` preview wiring follows in [watch-thumbnail-preview](/quest/0.22.x/watch-thumbnail-preview.md)).
  - Add unit tests verifying catalog declaration, on-demand gating (no encode work when unsubscribed), aspect-ratio scaling, interval throttling, and opt-out.
- **`moq` CLI (`rs/moq-cli/src/publish.rs`, `rs/moq-cli/src/transcode.rs`)**:
  - Attach `moq_video::thumbnail::Producer` (JPEG, ~320px preserving aspect ratio, ~5 s interval, on-demand only while subscribed) by default on `moq import capture` (when video is active) and `moq transcode` (via `moq_transcode::decoded`, which already exposes decoded source frames).
  - Expose an opt-out flag (`--no-thumbnail`, or matching `rs/moq-cli/src/args.rs` capture/transcode flag conventions; note capture replaced `--no-video`/`--no-audio` with `--video off`/`--audio off` while keeping boolean `--no-cursor`).
  - Add CLI arg and publish integration tests verifying default thumbnail catalog publication, on-demand encoding, and opt-out.
- Verify additive-only public API compatibility via `just api-diff --deny` (Rust and JS).

Public API: additive opt-out thumbnail option in `@moq/publish` and `moq` CLI (`import capture`, `transcode`). Wire: none.

## Closes

- [#12290](https://github.com/moq-dev/moq/issues/12290)
