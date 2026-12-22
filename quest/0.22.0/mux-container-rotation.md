# [S] Carry video rotation across moq-mux containers

## Goal

MP4, fMP4, and MKV imports and exports carry video rotation both ways via
`hang::catalog::Video.rotation` (snapping to clockwise quarter turns as catalog
updates already do, and refusing when a container's video tracks disagree on
rotation), while MPEG-TS and FLV exports warn when exporting rotated video that
those containers cannot represent.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of
[moq-dev/moq#12943](https://github.com/moq-dev/moq/issues/12943)): ✅ split
`#12943` into two `S` quests, landing
[Preserve language, MKV display size, and MKV audio seek points in moq-mux](/quest/0.22.0/mux-export-language-aspect-seek.md)
first, then carrying rotation across containers here (rejected: combining both
into one `M` quest).

- **Quarter-turn normalization**: match `hang`'s existing clockwise quarter-turn
  snapping (`0`/`90`/`180`/`270` degrees in
  `rs/hang/src/catalog/video/mod.rs:65,99`). Because `catalog.video.rotation` is
  shared across all video renditions, refuse on import when multiple video
  tracks in an MP4, fMP4, or MKV declare conflicting rotations.
- **MP4 and fMP4 (`tkhd.matrix`)**: `mp4-atom` `0.17.1` already exposes
  `Tkhd.matrix` (`a..w` fixed-point elements). On import
  (`rs/moq-mux/src/container/fmp4/import.rs`,
  `rs/moq-mux/src/container/mp4/import.rs`), decode rotation from each video
  track's `tkhd.matrix` upper-left 2x2 components (snapping to clockwise
  quarter turns and ignoring QuickTime translation offsets) into
  `catalog.video.rotation`, refusing when video tracks disagree on rotation. On
  export (`rs/moq-mux/src/container/fmp4/mod.rs:953-975`,
  `rs/moq-mux/src/container/fmp4/export.rs`, `rs/moq-mux/src/container/mp4.rs`),
  write the corresponding `tkhd.matrix` for synthesized and passed-through
  video tracks from `catalog.video.rotation`.
- **MKV (`ProjectionPoseRoll`)**: on import
  (`rs/moq-mux/src/container/mkv/import.rs:1425-1431`), update
  `matroska_projection` (which currently rejects any nonzero
  `ProjectionPoseRoll` as `Error::UnsupportedSpatial`) to extract rotation into
  `catalog.video.rotation` while continuing to refuse nonzero yaw/pitch and
  unsupported projections. On export
  (`rs/moq-mux/src/container/mkv/export.rs:1052-1090`), write a `Projection`
  element with `ProjectionPoseRoll` when `catalog.video.rotation` is nonzero,
  keeping `ProjectionPoseRoll` excluded from the `TrackChanged` compatibility
  check at `mkv/export.rs:610-614`. Verify the `ProjectionPoseRoll` sign
  convention against `ffmpeg` so phone and desktop players display exported
  files upright.
- **MPEG-TS and FLV warnings**: log a `tracing::warn!` on export
  (`rs/moq-mux/src/container/ts/export.rs`,
  `rs/moq-mux/src/container/flv/export.rs`) when `catalog.video.rotation` is
  nonzero, since neither container can represent display rotation.
- Cover round-trip rotation (0/90/180/270 and non-quarter-turn snapping) for
  MP4, fMP4, and MKV, conflicting-track refusal on import, and TS/FLV export
  warnings in tests.

Public API: additive at most (any new error variant on `#[non_exhaustive]`
`isobmff::Error` or `mkv::Error`). Wire: none (`catalog.video.rotation` already
exists in hang).

## Required

- [Preserve language, MKV display size, and MKV audio seek points in moq-mux](/quest/0.22.0/mux-export-language-aspect-seek.md) - touches `mkv/export.rs` and `fmp4/mod.rs` first and lands the metadata bug fixes ahead of rotation

## Closes

- [#12943](https://github.com/moq-dev/moq/issues/12943)

## Related

- [Android capture reports picture rotation in the catalog](/quest/0.24/android-capture-rotation.md) - covers Android camera capture only
