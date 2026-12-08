# [L] Same-resolution codec compatibility rungs and framerate halving in moq-transcode

## Goal

`moq_transcode::Rung` supports optional per-rung `codec` overrides (including same-resolution compatibility rungs such as HEVC or AV1 -> H.264 advertised with `preference: -1`) and optional `max_framerate` decimation (integer divisor halving such as 60 -> 30 fps or 50 -> 25 fps), so a single ladder can deliver both codec fallback at source resolution and lower-framerate downscale rungs. Non-goals: upscaling above source resolution, arbitrary non-integer framerate resampling, or AV1 encoding.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ extend `#[non_exhaustive]` `Rung` additively with optional `codec` and `max_framerate` fields instead of separate top-level compatibility flags (rejected: keeping `Ladder` strictly single-codec downscale-only with a separate `compat_h264` boolean).

- Extend `Rung` in `rs/moq-transcode/src/ladder.rs` with `pub codec: Option<moq_video::encode::Codec>`, `pub max_framerate: Option<moq_video::FrameRate>`, and `pub preference: Option<i8>` (defaulting to `None`, preserving all existing `Rung::new` callers).
- Update `Ladder::new` validation and runtime filtering in `rs/moq-transcode/src/catalog.rs`: validate strictly ascending `(bitrate, short_side)` within each codec group; allow a rung at `short_side == source.short_side` (or explicitly matching source size) when its resolved codec differs from the source video codec, defaulting its catalog `preference` to `-1` so capable players keep the source HEVC/AV1 rendition while legacy players fall back cleanly to H.264.
- Implement deterministic integer-divisor frame decimation in `rs/moq-transcode/src/rung.rs` when `source_fps > max_framerate` (choosing the smallest integer divisor `d >= 2` with `source_fps / d <= max_framerate`, always keeping group-leading keyframes, preserving exact source PTS on kept frames, and updating advertised `framerate` in the derivative catalog).
- Expose matching optional per-rung syntax on `moq transcode` in `rs/moq-cli`.
- Verify with unit tests for ladder validation, preference signaling, 60 -> 30 fps and 50 -> 25 fps decimation PTS/keyframe alignment, and an end-to-end HEVC 1080p60 -> H.264 1080p60 + 720p30 transcode test.

Public API: additive fields on `#[non_exhaustive]` `moq_transcode::Rung` and additive `moq transcode` CLI flags. Wire: none (uses existing `hang` catalog `preference` and `framerate` fields).
