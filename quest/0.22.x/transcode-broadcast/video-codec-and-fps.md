# [L] Same-resolution codec compatibility rungs and framerate halving in moq-transcode

## Goal

`moq_transcode::Rung` supports optional per-rung `codec` overrides (including same-resolution compatibility rungs such as HEVC or AV1 -> H.264 advertised with `preference: -1`) and optional `max_framerate` decimation (integer divisor halving such as 60 -> 30 fps or 50 -> 25 fps), so a single ladder can deliver both codec fallback at source resolution and lower-framerate downscale rungs. Non-goals: upscaling above source resolution, arbitrary non-integer framerate resampling, or AV1 encoding.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ extend `#[non_exhaustive]` `Rung` additively with optional `codec` and `max_framerate` fields instead of separate top-level compatibility flags (rejected: keeping `Ladder` strictly single-codec downscale-only with a separate `compat_h264` boolean).

- Extend `Rung` in `rs/moq-transcode/src/ladder.rs` with `pub codec: Option<moq_video::encode::Codec>` and `pub max_framerate: Option<moq_video::FrameRate>` (defaulting to `None`, preserving all existing `Rung::new` callers).
- Update `Ladder::new` validation, `resolve_rungs`, track naming (`Names`), probe caching, and rung reconciliation in `rs/moq-transcode/src/catalog.rs` and `rs/moq-transcode/src/rung.rs`:
  - Validate strictly ascending `(bitrate, short_side)` within each codec group.
  - Apply the `resolve_rungs` size and bitrate ceiling filters per codec group against matching-codec sources only, so a codec-changing compatibility rung at source resolution (such as an H.264 1080p60 rung at 8 Mbps from an HEVC 1080p60 source at 6 Mbps) is not dropped for exceeding the HEVC source's bitrate, while still refusing upscaling above source resolution.
  - Include the resolved output codec in track naming (`Names`), probe cache keys, and reconciliation shape keys so same-geometry H.264 and HEVC rungs never collide or reuse incompatible immutable codec metadata.
  - Update `inherit` so any rung whose resolved codec differs from the source video codec keeps its own preference tier below the source (`source.preference.saturating_sub(1)`, typed as `i32` matching `hang::catalog::VideoConfig::preference`), applying that same tier uniformly to all fallback-codec rungs (for example, both the H.264 1080p60 and H.264 720p30 rungs derived from an HEVC source get `-1`) so an H.264-only player compares bitrate and size across all H.264 rungs instead of discarding the compatibility rung.
- Implement deterministic integer-divisor frame decimation in `rs/moq-transcode/src/rung.rs` when `source_fps > max_framerate` (choosing the smallest integer divisor `d >= 2` with `source_fps / d <= max_framerate`, always keeping group-leading keyframes, preserving exact source PTS on kept frames, and updating advertised `framerate` in the derivative catalog).
- Expose matching optional per-rung syntax on `moq transcode` in `rs/moq-cli`.
- Verify with unit tests for per-codec ladder validation, probe/reconciliation key separation across codecs, uniform fallback preference signaling, 60 -> 30 fps and 50 -> 25 fps decimation PTS/keyframe alignment, and an end-to-end HEVC 1080p60 (6 Mbps) -> H.264 1080p60 (8 Mbps) + H.264 720p30 transcode test.

Public API: additive fields on `#[non_exhaustive]` `moq_transcode::Rung` and additive `moq transcode` CLI flags. Wire: none (uses existing `hang` catalog `preference` and `framerate` fields).
