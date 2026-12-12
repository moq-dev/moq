# [L] JIT audio transcoding in moq-transcode (AAC to Opus and Windows AAC)

## Goal

`moq-transcode` transcodes audio renditions on demand using `moq-audio` (decoding a shared source audio track once and encoding each subscribed target audio rung, without waiting for video on audio-only broadcasts), immediately enabling AAC-LC -> Opus on every platform including Linux (bridging RTMP/SRT/HLS ingests to WHEP and browsers) and Opus -> AAC on Windows (via Media Foundation) and macOS (via AudioToolbox), while failing loudly when a requested target codec has no encoder or decoder on the current host (such as AAC encoding on Linux until pure-Rust AAC lands). Non-goals: FFmpeg linkage, loudness normalization (LUFS), or Linux AAC encoding / AC-3 decoding (delivered by [pure-rust-aac-ac3](/quest/0.22.x/transcode-broadcast/pure-rust-aac-ac3.md)).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ add `Config.audio` target rungs (`#[non_exhaustive]` `AudioRung { codec, bitrate, channels }`) in `rs/moq-transcode`, keeping source audio referenced when `Config.source` is set and encoding derivative audio rungs only while subscribed (rejected: always transcoding audio eagerly; adding FFmpeg audio dependencies).

- Extend `rs/moq-transcode/src/config.rs` with additive `audio: Vec<AudioRung>` (default empty, preserving existing video-only behavior) and expose matching CLI flags on `moq transcode` in `rs/moq-cli`.
- Decouple `Transcoder::run` (`rs/moq-transcode/src/lib.rs`) from requiring a usable video rendition before publishing the derivative catalog or serving requests: publish audio catalog entries and serve audio rung requests as soon as audio is ready so audio-only AAC/Opus broadcasts work cleanly without a video track.
- Mirror video rungs' demand lifecycle in `rs/moq-transcode/src/catalog.rs` and a new audio pipeline module: advertise derivative audio renditions (preserving `lang` and `label` from each source audio rendition, skipping a target codec when the source already uses it), subscribe and decode the source audio track once only when at least one derived audio rung has a subscriber, resample/remix as needed through `moq-audio`, and encode group-aligned output tracks.
- Validate target audio codec availability at setup / catalog resolution and fail loudly on unsupported source or target codecs on the host (never silently dropping a requested audio rung).
- Add unit and integration tests covering AAC-LC -> Opus transcoding on Linux (including audio-only AAC fMP4 broadcasts and RTMP/fMP4 ingest -> `moq transcode` -> WHEP/watch playback), zero-subscriber idle dormancy, dynamic catalog audio rendition changes, and on-demand past-group fetch.

Public API: additive `AudioRung` and `Config.audio` in `rs/moq-transcode`, plus additive `moq transcode` CLI flags. Wire: none.
