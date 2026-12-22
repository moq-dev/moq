# [M] Pure-Rust AAC in moq-audio for Linux audio transcoding

## Goal

Integrate a pure-Rust AAC codec (`oxideav-aac`, AAC-LC encode plus multichannel and HE-AAC decode) into `rs/moq-audio` once it passes provenance, conformance (`rs/moq-audio/src/decode/test_data/`), encode-quality, fuzzing, MSRV, and compile-time checks, so Linux hosts running `moq-transcode` transcode browser/WebRTC Opus -> AAC (for Safari HLS and RTMP egress) and broadcast AC-3/E-AC-3 -> AAC without FFmpeg or C codec libraries.

Non-goals: removing native AudioToolbox or Media Foundation backends on Apple/Windows, or adding FFmpeg linkage.

## Plan

Decided 2026-12-17 (maintainer, closing [moq-dev/kodecs#222](https://github.com/moq-dev/kodecs/issues/222) after the decision below): ✅ evaluate [`oxideav-aac`](https://crates.io/crates/oxideav-aac/0.2.0) 0.2.0 first (MIT, by the author of `oxideav-ac3`, which passed the same checks) and reopen that issue only if it fails provenance, encode quality, conformance, or fuzzing (rejected: writing `kodecs-aac` from scratch first). This supersedes its wait for a clean-room `kodecs-aac`.

Decided 2026-12-17 (maintainer, on [moq-dev/moq#12349](https://github.com/moq-dev/moq/pull/12349)):
- ✅ Reject `rusty_aac` and wait on a clean-room AAC in [moq-dev/kodecs#222](https://github.com/moq-dev/kodecs/issues/222) (rejected: asking upstream to relicense; accepting `rusty_aac`; holding AC-3 for AAC). `rusty_aac 2.3.0` (Apache-2.0) translates FFmpeg's LGPL-2.1+ `libavcodec/aac/aacdec.c`: `src/decode/layout.rs` `sniff_channel_order`/`assign_channels` follow FFmpeg line for line, including the nine-swap 22.2 reorder, and `src/decode/mod.rs` `get_che` ports "the reference's switch on chan_config". Its encoder uses decoder internals, so the crate cannot be taken encoder-only.
- ✅ Narrow this quest to AAC: AC-3 and E-AC-3 landed through `oxideav-ac3` in that PR, and a quest-claim PR cannot add a separate AAC quest, so this one keeps its path.

Steps:
1. **Audit `oxideav-aac`**, and stop here if it fails: license and provenance (no translated GPL/LGPL code), `unsafe` usage, panic safety on untrusted bitstreams (seeded mutation through the backend as `oxideav`'s tests do, malformed and truncated packets), compile CPU impact, and crate size.
2. **Decode**: add it as a software backend beside symphonia in `rs/moq-audio/src/decode/backend/`, joining `conformance.rs` for every AAC vector (`aac-speech.mp4`, `aac-44100-stereo.mp4`, `aac-48000-stereo.mp4`, `aac-surround.mp4`, `aac-he-v1.{mp4,ts}`, `aac-he-v2.{mp4,ts}`), and decide whether it replaces `symphonia-codec-aac` (noting `quest/0.24/audio-decode-symphonia-mp3-flac.md` separately uses `symphonia`).
3. **Encode**: add an AAC-LC software encoder backend in `rs/moq-audio/src/encode/` behind `encode::Codec::Aac` (keeping AudioToolbox and Media Foundation where implemented), with spectral/SNR/round-trip checks and `AudioSpecificConfig` + raw AU framing.
4. **Verify `moq-transcode` end-to-end on Linux**: Opus -> AAC-LC exported through `moq export hls` and `moq export rtmp`, and AC-3/E-AC-3 -> AAC-LC from the MPEG-TS fixtures, with tests in `rs/moq-audio` and `rs/moq-transcode` (flipping `unavailable_targets_fail_before_publication`'s Linux AAC refusal).

Public API: additive codec availability on Linux (no breaking signatures). Wire: none.

## Closes

- [#11172](https://github.com/moq-dev/moq/issues/11172)
