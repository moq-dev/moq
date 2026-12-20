# Broadcast transcoding upgrades in moq-transcode

## Goal

`moq-transcode` supports demand-driven audio transcoding (AAC <-> Opus and AC-3/E-AC-3 -> AAC/Opus, backed by pure-Rust codecs on Linux with zero FFmpeg linkage), same-resolution video codec compatibility rungs (such as HEVC/AV1 -> H.264), framerate halving (60 -> 30 fps), and auto-deinterlacing of 1080i broadcast feeds so any ingest reaches any gateway or browser. Non-goals: 10-bit HDR / tone-mapping (dropped), AV1/VP9 encoding (AV1 encoding tracked in `/quest/0.22.x/av1-encode/README.md`), loudness normalization (LUFS), or FFmpeg dependencies.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`):

- ✅ Keep `moq-audio` and `moq-transcode` free of FFmpeg; build pure-Rust Linux AAC and AC-3/E-AC-3 support (updated 2026-12-09 in [pure-rust-aac-ac3](/quest/0.22.x/transcode-broadcast/pure-rust-aac-ac3.md): AC-3/E-AC-3 landed through `oxideav-ac3`, and AAC waits on a clean-room `kodecs-aac` after `rusty_aac` failed provenance), while landing AAC -> Opus and core audio-rung plumbing immediately on existing `moq-audio` (rejected: linking FFmpeg `libavcodec`; linking `fdk-aac`; Opus-only Linux output).
- ✅ Extend `#[non_exhaustive]` `moq_transcode::Rung` additively with optional `codec` and `max_framerate`, plus `Config.audio` targets and `Config.deinterlace` (rejected: separate top-level `compat_h264` flag beside a single-codec ladder).
- ✅ Milestone `0.22.x-later` as Wave 2 patch-safe additive work (rejected: `0.24.0`).

This epic README owns the final cross-feature verification and documentation once all children merge:

- Verify the end-to-end broadcast transcode matrix: RTMP AAC -> WHEP Opus, WebRTC/browser Opus -> HLS AAC (on Linux via pure-Rust AAC), broadcast MPEG-TS AC-3 -> Opus/AAC (on Linux via pure-Rust AC-3), HEVC 1080p60 -> H.264 1080p60 compatibility rung plus 720p30 downscale, and 1080i interlaced TS -> progressive 720p30.
- Update `doc/bin/cli.md` and `rs/moq-transcode` docs with the new audio, codec, framerate, and deinterlace knobs.
- File a follow-up issue to try and promote the upgraded `moq transcode` pipeline.

Public API: additive (`#[non_exhaustive]` `moq_transcode::Rung` and `Config` fields, `moq transcode` CLI flags). Wire: none.
