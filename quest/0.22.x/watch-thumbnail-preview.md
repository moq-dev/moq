# [M] Watch thumbnail previews and hover playback

## Goal

Viewers in Rust (`hang`) and JS (`@moq/hang`, `@moq/watch`) can discover and fetch the latest still from a broadcast's `thumbnail` catalog section without subscribing to full video (leaving broadcasts with no thumbnails, including data-only broadcasts, untouched), and `demo/web` demonstrates visible-only thumbnail previews with muted video playback on hover or keyboard focus that releases playback and restores the still on leave.

## Plan

Settled 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11384](https://github.com/moq-dev/moq/issues/11384)):
- ✅ Build viewer snapshot reads and the web viewer hover/focus demo on the dedicated [Hang thumbnail section](https://github.com/moq-dev/moq/pull/11875). Rejected using `binary` snapshot tracks or closing the issue as a duplicate and deferring viewer/demo work.

Implementation guidance:
- **Snapshot discovery and reader parity (`rs/hang`, `js/hang`, `js/watch`)**: add an additive reader helper/consumer in Rust (`hang`) and JS (`@moq/hang`, `@moq/watch`) that selects a rendition from the catalog's `thumbnail` section and fetches/reads the latest still group on demand without subscribing to full video or audio tracks. Leave broadcasts with no `thumbnail` section or renditions (including data-only broadcasts) alone without opening media subscriptions.
- **Web viewer demo (`demo/web/src/watch.html`, `demo/web/src/index.ts`)**: use visibility tracking (`IntersectionObserver` or `@moq/watch`'s visibility signals) so offscreen tiles hold no thumbnail or media subscriptions; visible idle tiles display the latest thumbnail still (falling back cleanly when a broadcast advertises none); hovering or keyboard-focusing a tile starts muted video playback, and moving hover/focus away releases playback and restores the still while preserving click-to-activate audio.
- **Verification**: verify Rust and JS agree on catalog thumbnail discovery and reading the latest snapshot bytes (including when a preview is absent), plus tests covering visible-only fetching and hover/focus playback start and release in the web viewer.

Public API: additive thumbnail reader/preview support in `hang`, `@moq/hang`, and `@moq/watch`. Wire: none (uses the `thumbnail` catalog section).

## Closes

- [#11384](https://github.com/moq-dev/moq/issues/11384)
