# [S] Fix thumbnail refresh thread spawn and revert half-baked JS thumbnail preview

## Goal

`moq_video::thumbnail::Producer` reuses a worker thread instead of spawning a new OS thread on every refresh, `hang::catalog::Thumbnail` (Rust and JS) and `hang::thumbnail::Consumer` remain available for `kixel.ai`, and the half-baked JS preview surface (`@moq/watch` `Thumbnail`, `@moq/hang` `Thumbnail.Consumer`, and `demo/web` thumbnail UI from [moq-dev/moq#12268](https://github.com/moq-dev/moq/pull/12268)) is reverted until stock publishers and the redesigned preview API land in `0.22.x`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ keep `hang::catalog::Thumbnail`, `hang::thumbnail::Consumer`, and `moq_video::thumbnail` (fixing its per-refresh OS thread spawn) for `kixel.ai` desktop screenshots, and revert `#12268`'s JS preview surface back to [quest/0.22.x/watch-thumbnail-preview.md](/quest/0.22.x/watch-thumbnail-preview.md) (rejected: reverting all of `#11875` and `#12268`; keeping `#12268`'s broken `Thumbnail.Source` shape before stock publishers exist).

Steps:
- In `rs/moq-video/src/thumbnail.rs` (from [moq-dev/moq#11875](https://github.com/moq-dev/moq/pull/11875)), replace the per-refresh `std::thread::Builder::new().name("moq-thumbnail").spawn(...)` in `Producer::poll_refresh` with a single lazily spawned worker thread (or reusable channel worker) owned by `Producer` so steady-state thumbnail refreshes spawn zero OS threads. Keep cancellation/drop cleanup clean.
- Revert the JS preview parts of `#12268`: remove `Thumbnail` namespace from `js/watch` (`js/watch/src/thumbnail.ts`, `js/watch/api/index.api.md`), remove `Thumbnail.Consumer` from `js/hang` (`js/hang/src/thumbnail.ts`, `js/hang/api/index.api.md`), and revert the `demo/web` thumbnail tile UI, while keeping `Catalog.Thumbnail` / `ThumbnailSchema` / `ThumbnailConfig` / `ThumbnailBox` in `js/hang/src/catalog/` (for Rust/JS catalog parity) and `hang::thumbnail::Consumer` in `rs/hang`.
- Verify `just api-diff --deny --changed=origin/release rust js` passes cleanly.

Public API: removes unpublished `@moq/watch` `Thumbnail` and `@moq/hang` `Thumbnail.Consumer`; keeps `hang::catalog::Thumbnail`, `hang::thumbnail::Consumer`, and `moq_video::thumbnail`. Wire: none.

## Related

- [Watch thumbnail previews and hover playback](/quest/0.22.x/watch-thumbnail-preview.md) - re-lands the redesigned JS preview alongside `publish-thumbnails.md`
- [Clean up 0.22.x JS additive optional shims](/quest/0.23/js-022-additive-shims.md) - makes `Skipped.thumbnail` non-optional in `0.23`
