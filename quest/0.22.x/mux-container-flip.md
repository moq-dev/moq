# [S] Carry horizontal video flip across moq-mux containers

## Goal

MP4, fMP4 (including `fmp4::Muxer`, `moq-hls`, and `mp4::Reader`), and MKV imports and exports carry `hang::catalog::Video.flip` (horizontal mirror applied after `video.rotation`) both ways, accepting Matroska `ProjectionPoseYaw` of `+-180` with zero pitch on flat video per RFC 9559 section 5.1.4.1.28.44 / FFmpeg while continuing to refuse other yaw/pitch values, refusing containers whose video tracks disagree on flip, and warning on MPEG-TS and FLV exports.

Non-goals: other yaw or pitch values, spherical video, or publish UI for flip.

## Plan

Imported 2026-12-22 from [#13161](https://github.com/moq-dev/moq/issues/13161).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13161](https://github.com/moq-dev/moq/issues/13161)): ✅ plan `[S]` quest in `0.22.x` accepting Matroska yaw `+-180` with zero roll/pitch (RFC 9559 section 5.1.4.1.28.44 / FFmpeg) as horizontal flip while continuing to refuse other yaw/pitch values, carrying `video.flip` across MP4, fMP4, and MKV both ways (additive `Muxer::with_flip` and `mp4::Track::flip`), and warning on TS and FLV (rejected: MP4/fMP4 only without MKV yaw `+-180`; dropping without a quest).

Verified locations on `origin/main` (note: `rs/moq-mux/src/container/rotation.rs` and container rotation support come from [#13159](https://github.com/moq-dev/moq/pull/13159), and `Muxer::with_rotation` / `mp4::Track::rotation` come from [Carry video rotation in fMP4 Muxer (HLS export) and mp4 Reader](/quest/0.22.0/hls-and-mp4-reader-rotation.md)):

- `rs/hang/src/catalog/video/mod.rs`: `Video.rotation` (lines 64-67), `Video.flip` (lines 69-73), `VideoProperties.flip` (line 85: "Flip horizontally after rotation, or clear the explicit value when absent"), and `Video::set_properties` (lines 177-183).
- `js/video/src/presentation.ts`: `Presentation` (lines 1-9) and `canvasPresentationTransform` (lines 54-78), which rotates clockwise first (lines 61-74) and applies horizontal flip via `flipMatrix` afterward (line 76).
- `rs/moq-mux/src/container/mkv/import.rs`: `matroska_projection` (lines 1480-1505 on `origin/main`; [#13159](https://github.com/moq-dev/moq/pull/13159) allows flat `ProjectionPoseRoll` while continuing to refuse nonzero yaw/pitch and roll on spherical video).
- `rs/moq-mux/src/container/fmp4/muxer.rs` and `rs/moq-mux/src/container/mp4/index.rs`: extended by `/quest/0.22.0/hls-and-mp4-reader-rotation.md` with `Muxer::with_rotation` and `mp4::Track::rotation`.

Implementation steps, risks, and catches:

1. **ISO BMFF (`tkhd.matrix`)**:
   - Extend `#13159`'s rotation module (`rs/moq-mux/src/container/rotation.rs`) so orientation carries both quarter-turn rotation and horizontal flip in catalog order (clockwise turn first, then horizontal mirror).
   - **Early-return catch**: `#13159`'s `Rotation::write_matrix` currently compares only the turn (`Self::from_matrix(&tkhd.matrix).0 == self`) before returning early; update it to compare flip as well as turn so toggling flip without changing rotation still rewrites `tkhd.matrix` (with matching translation offsets back to the origin).
   - Carry `video.flip` both ways in `mp4::Import`, `fmp4::Import`, `mp4::Export`, and `fmp4::Export` (removing the "mirroring is not carried" warning from `Shared::from_traks`).
   - Add additive `Muxer::with_flip(Option<bool>)` on `moq_mux::container::fmp4::Muxer` (matching `with_rotation` and `with_timescale`), wire `catalog.video.flip` through `moq-hls` (`Rendition::matches_video` rebuilds on live flip change and `Rendition::muxer` passes `with_flip`), and add additive `pub flip: Option<bool>` on `#[non_exhaustive]` `moq_mux::container::mp4::Track`.
2. **Matroska (`ProjectionPoseYaw` and `ProjectionPoseRoll`)**:
   - On flat video (`ProjectionType == 0`), accept `ProjectionPoseYaw` of `+180.0` or `-180.0` with zero `ProjectionPosePitch` as horizontal flip (RFC 9559 section 5.1.4.1.28.44 / FFmpeg), while continuing to refuse any other nonzero yaw or pitch value and any nonzero pose on spherical video (`ProjectionType == 1`).
   - **Roll sign inversion catch**: Matroska applies yaw (`+-180`, horizontal flip) before rolling, whereas the catalog rotates before flipping (`F * R(theta) = R(-theta) * F`). Therefore, when flipped, the Matroska roll sign inverts (`+R` instead of `-R`: clockwise 90 maps to roll `+90.0`, 270 to `-90.0`, 180 to `180.0`, and 0 to `0.0`). Apply this inversion consistently on both MKV import and MKV export (writing `ProjectionPoseYaw(180.0)` and the sign-adjusted `ProjectionPoseRoll` when flipped).
3. **Track disagreement and caller-set flip preservation**:
   - Refuse import when a container's video tracks disagree on flip by adding an additive mismatch error variant on `#[non_exhaustive]` `isobmff::Error` and `mkv::Error` (preserving `#13159`'s `RotationMismatch`).
   - Mirror `#13159`'s `imported_rotation` guard in `rs/moq-mux/src/catalog/producer.rs` with an `imported_flip` guard so importing an unflipped file clears only a flip set by an earlier import and never clears a caller-set `catalog.video.flip`.
4. **MPEG-TS and FLV export warnings**:
   - Extend `#13159`'s `Unsupported` warning tracker in `rs/moq-mux/src/container/ts/export.rs` and `rs/moq-mux/src/container/flv/export.rs` so exporting video with `catalog.video.flip == Some(true)` logs a `tracing::warn!` (without spamming on unchanged catalogs).

Verification:

- Round-trip tests covering all eight orientations (4 quarter turns x 2 flip states) through MP4, fMP4 (including `fmp4::Muxer` and `mp4::Reader`), and MKV, cross-checked against `ffmpeg` decoded frames so pixel orientation is proven independently for every combination (especially flipped 90 and 270 in MKV and `tkhd.matrix` offsets in MP4/fMP4).
- Regression test confirming `write_matrix` rewrites `tkhd.matrix` when flip changes while rotation stays the same.
- Import tests refusing multi-track flip mismatches in MP4, fMP4, and MKV, refusing non-`+-180` yaw / nonzero pitch / spherical yaw in MKV, and preserving a caller-set `video.flip` on unflipped import.
- Export tests verifying MPEG-TS and FLV warnings fire when `video.flip == Some(true)`.

Public API: additive (`moq_mux::container::fmp4::Muxer::with_flip`, `moq_mux::container::mp4::Track::flip` on `#[non_exhaustive]` `Track`, and additive mismatch error variant(s) on `#[non_exhaustive]` `isobmff::Error` and `mkv::Error`). Wire: none (`catalog.video.flip` already exists in `hang`).

## Required

- [Carry video rotation in fMP4 Muxer (HLS export) and mp4 Reader](/quest/0.22.0/hls-and-mp4-reader-rotation.md) - adds `Muxer::with_rotation`, HLS rotation matching, and `mp4::Track::rotation` that flip extends

## Waiting

- moq-dev/moq: [moq-dev/moq#13159](https://github.com/moq-dev/moq/pull/13159) merges to `main`, landing `rs/moq-mux/src/container/rotation.rs` and container rotation support (check with `gh pr view 13159 -R moq-dev/moq --json state`)

## Closes

- [#13161](https://github.com/moq-dev/moq/issues/13161)
