# [S] Expose pure Ladder::resolve catalog resolution API in moq-transcode

## Goal

`moq-transcode` exposes a pure additive catalog resolution API sharing `Ladder::yields` source selection and even-dimension geometry without subscribing or probing encoders.

## Plan

Imported 2026-12-15 (maintainer pick). `Ladder::yields` (`rs/moq-transcode/src/ladder.rs:145`) returns the candidate `Rung`s a catalog produces, forcing callers that estimate output pixels to duplicate source ranking, codec-support filtering, and even-dimension rounding from private `catalog::resolve_rungs` (`rs/moq-transcode/src/catalog.rs:304`).

- Add an additive `Ladder::resolve(&self, video: &hang::catalog::Video)` method in `rs/moq-transcode/src/ladder.rs` returning `#[non_exhaustive]` resolved plan types carrying the chosen source rendition name and each resolved rung's configured `short_side`, output `size: moq_video::Size` (matching `active::Rendition::size(&self) -> moq_video::Size` already exposed in `rs/moq-transcode/src/active.rs:104`), and `bitrate: moq_net::bandwidth::Rate`.
- Share the source selection and geometry calculation directly with `catalog::resolve_rungs` and rewrite `Ladder::yields` to wrap `Ladder::resolve` so the two paths cannot drift.
- Keep `Ladder::resolve` completely pure: no media subscription, no decoder probe, and no encoder probe.
- Coordinate with Auto-deinterlace interlaced broadcast sources (open PR [moq-dev/moq#11889](https://github.com/moq-dev/moq/pull/11889)): if `Deinterlace::Auto` is on `main` when this runs, share its same-size progressive rung admission rule for interlaced sources (matching `Ladder::yields`).
- Add parity tests verifying `Ladder::resolve` and `Ladder::yields` agree across portrait sources, odd aspect ratios (even-dimension rounding), disabled renditions, multiple ranked sources, unknown/equal bitrates, unusable framerates, and interlaced sources.

Public API: additive `Ladder::resolve` method and `#[non_exhaustive]` resolved rung/plan structs using `moq_video::Size` in `rs/moq-transcode`. Wire: none.

## Closes

- [#12015](https://github.com/moq-dev/moq/issues/12015)
