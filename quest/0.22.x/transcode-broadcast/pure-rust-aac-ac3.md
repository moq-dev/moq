# [M] Evaluate and adopt rusty_aac and oxideav-ac3 in moq-audio for Linux audio transcoding

## Goal

Evaluate and, if they pass provenance, conformance (`rs/moq-audio/src/decode/test_data/`), encode-quality, fuzzing, MSRV, and compile-time checks, integrate pure-Rust `rusty_aac` (AAC-LC encode plus multichannel/HE-AAC decode) and `oxideav-ac3` (AC-3 and E-AC-3 decode) into `rs/moq-audio`, enabling Linux hosts running `moq-transcode` to transcode browser/WebRTC Opus -> AAC (for Safari HLS and RTMP egress) and broadcast MPEG-TS AC-3/E-AC-3 -> Opus/AAC without FFmpeg or C codec libraries (reopening `moq-dev/kodecs#222` or `#223` only if a candidate fails verification).

Non-goals: removing native AudioToolbox or Media Foundation backends on Apple/Windows, or adding FFmpeg linkage.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11172](https://github.com/moq-dev/moq/issues/11172), superseding the 2026-12-07 `kodecs-aac`/`kodecs-ac3` wait after `moq-dev/kodecs#222` and `#223` were closed):
- ✅ Evaluate pure-Rust `rusty_aac` (Apache-2.0, MSRV 1.85, zero runtime deps, from `Remade-With-Rust/remade_ffmpeg_rs`) and `oxideav-ac3` (`0.0.12`, MSRV `1.95.0`) instead of waiting on `kodecs-aac`/`kodecs-ac3` (rejected: keeping this quest deadlocked on closed `kodecs#222`/`#223`).
- ✅ Pull [rust-1-96-msrv](/quest/0.22.x/rust-1-96-msrv.md) forward from `m4` into `0.22.x` as a `Required` prerequisite so `oxideav-ac3 0.0.12`'s `1.95.0` MSRV (verified on crates.io, correcting the issue's `1.80` claim) is satisfied cleanly without per-crate library MSRV overrides (rejected: splitting AAC and AC-3 across separate quests; dropping `oxideav-ac3` on MSRV).

Steps:
1. **Audit both crates before wiring them in**:
   - Check license/provenance (`rusty_aac` originates from `remade_ffmpeg_rs`), `unsafe` usage, panic-safety on untrusted bitstreams (fuzz-test decode inputs, including malformed/truncated packets and `reduced_block_eac3_is_a_packet_error`), compile CPU impact, and crate sizes.
   - Verify decode conformance against every existing fixture in `rs/moq-audio/src/decode/test_data/` (`aac-speech.mp4`, `aac-44100-stereo.mp4`, `aac-48000-stereo.mp4`, `aac-surround.mp4`, `aac-he-v1.{mp4,ts}`, `aac-he-v2.{mp4,ts}`, `ac3-surround.ts`, `eac3-surround.ts`) and verify `rusty_aac` AAC-LC encode quality (spectral/SNR/round-trip checks and `AudioSpecificConfig` + raw AU framing).
   - If either crate fails provenance, quality, conformance, or fuzz safety, stop and report findings (reopening `moq-dev/kodecs#222` or `#223` for the rejected codec rather than shipping a broken backend).
2. **Integrate into `rs/moq-audio`**:
   - Add passing crate(s) as workspace dependencies in `Cargo.toml` and wire them into `rs/moq-audio/src/aac.rs`, `encode/`, and `decode/` (keeping native Media Foundation on Windows and AudioToolbox on Apple wherever implemented).
   - If `rusty_aac` passes mono/stereo AAC-LC conformance cleanly alongside multichannel/HE-AAC, decide whether to replace `symphonia-codec-aac` or keep it (noting `quest/0.24/audio-decode-symphonia-mp3-flac.md` separately uses `symphonia`).
3. **Verify `moq-transcode` end-to-end on Linux**:
   - Opus -> AAC-LC exported cleanly through `moq export hls` and `moq export rtmp`, and AC-3/E-AC-3 -> Opus and AAC-LC ingested from MPEG-TS fixtures.
   - Add audio quality, framing, multichannel layout, and malformed-input tests in `rs/moq-audio` and `rs/moq-transcode`.

Public API: additive codec availability on Linux (no breaking signatures). Wire: none.

## Required

- [Raise workspace MSRV to Rust 1.96 and adopt useful 1.92 to 1.96 features](/quest/0.22.x/rust-1-96-msrv.md) - `oxideav-ac3 0.0.12` declares `rust-version = "1.95.0"`
- [JIT audio transcoding in moq-transcode (AAC to Opus and Windows AAC)](/quest/0.22.x/transcode-broadcast/audio-rungs.md) - provides the audio rung pipeline in `moq-transcode`

## Closes

- [#11172](https://github.com/moq-dev/moq/issues/11172)
