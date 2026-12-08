# [M] Adopt kodecs-aac and kodecs-ac3 in moq-audio for Linux audio transcoding

## Goal

`rs/moq-audio` integrates pure-Rust `kodecs-aac` (AAC-LC encode and decode) and `kodecs-ac3` (AC-3 and E-AC-3 decode) from `moq-dev/kodecs`, enabling Linux hosts running `moq-transcode` to transcode browser/WebRTC Opus -> AAC (for Safari HLS and RTMP egress) and broadcast MPEG-TS AC-3/E-AC-3 -> Opus/AAC without FFmpeg or C codec libraries. Non-goals: removing native AudioToolbox or Media Foundation backends on Apple/Windows, or adding FFmpeg linkage.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ adopt pure-Rust `kodecs-aac` and `kodecs-ac3` in `moq-audio` for Linux AAC encoding and AC-3/E-AC-3 decoding (rejected: FFmpeg `libavcodec`; `fdk-aac`; leaving Linux Opus -> AAC unsupported).

- Add `kodecs-aac` and `kodecs-ac3` workspace dependencies in `Cargo.toml` and wire them into `rs/moq-audio/src/aac.rs`, `encode/`, and `decode/` (keeping AudioToolbox on Apple and Media Foundation on Windows as platform defaults where preferred, with `kodecs-aac`/`kodecs-ac3` providing full Linux and cross-platform software support).
- Verify `moq-transcode` end-to-end on Linux for Opus -> AAC-LC (exported cleanly through `moq export hls` and `moq export rtmp`) and AC-3/E-AC-3 -> Opus and AAC-LC (ingested from MPEG-TS fixtures).
- Add audio quality, framing (`AudioSpecificConfig` + raw AUs), multichannel layout, and malformed-input tests in `rs/moq-audio` and `rs/moq-transcode`.

Public API: additive codec availability on Linux (no breaking signatures). Wire: none.

## Waiting

- moq-dev/kodecs: [moq-dev/kodecs#222](https://github.com/moq-dev/kodecs/issues/222) publishes `kodecs-aac` on crates.io. Check with `cargo info kodecs-aac`.
- moq-dev/kodecs: [moq-dev/kodecs#223](https://github.com/moq-dev/kodecs/issues/223) publishes `kodecs-ac3` on crates.io. Check with `cargo info kodecs-ac3`.

## Required

- [JIT audio transcoding in moq-transcode (AAC to Opus and platform AAC)](/quest/0.22.x-later/transcode-broadcast/audio-rungs.md) - provides the audio rung pipeline in `moq-transcode`
