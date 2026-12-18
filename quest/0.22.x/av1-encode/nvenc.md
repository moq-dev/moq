# [M] NVENC AV1 encoding and shared Codec::Av1 surface

## Goal

`moq-video` encodes AV1 through NVENC (`NV_ENC_CODEC_AV1_GUID`) where the queried NVIDIA device and driver support it (Ada+) with AV1 sequence header OBUs repeated on every keyframe for late joiners, `moq-transcode` supports AV1 rungs, `moq-ffi` and all language wrappers expose AV1 encoding, and unsupported hardware refuses AV1 cleanly so `Backend::Auto` falls through.

## Plan

Unparked 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12147](https://github.com/moq-dev/moq/issues/12147)): ✅ split NVENC AV1 and VA-API AV1 into separate quests so NVENC does not block on upstream `kodecs-vaapi` and VA-API does not block on an Ada GPU. Whichever of `nvenc.md` or `vaapi.md` lands first ships the shared `Codec::Av1` surface below; the second reuses it.

Guidance:

1. **Shared `moq-video` AV1 surface** (if not already landed by `vaapi.md`):
   - Add `Codec::Av1` to `#[non_exhaustive]` `moq_video::encode::Codec` (`as_str` `"av1"`, `FromStr`, `bitrate_scale` ~0.6), and update every non-AV1 encoder backend's `probe()` / `open()` to refuse `Codec::Av1` cleanly so `Backend::Auto` falls through.
   - Add an AV1 arm to `encode::Publisher` (`rs/moq-video/src/encode/publisher.rs`) using `moq_mux::codec::av1`'s `Split`/`Import` to emit `av01` tracks and catalog configs.
2. **NVENC AV1 backend (`rs/moq-video/src/encode/backend/nvenc.rs`)**:
   - Wire `Codec::Av1 => NV_ENC_CODEC_AV1_GUID` (already exported by `kodecs_nvenc::sys::guid`) and AV1 profile/config setup while keeping `libnvidia-encode.so` runtime-loaded.
   - Configure NVENC to repeat the Sequence Header OBU on every keyframe (matching `repeatSPSPPS` for H.264/H.265) and honor `FORCEIDR` for requested cuts so mid-stream late joiners can decode from any group.
   - Query AV1 capability at probe/construction and refuse cleanly on pre-Ada devices (such as Ampere RTX 3070 Ti).
3. **`moq-transcode` and `moq-cli`**:
   - Enable AV1 rungs on top of per-rung `codec` (landed by `video-codec-and-fps.md`, open PR [moq-dev/moq#12377](https://github.com/moq-dev/moq/pull/12377)), verifying `video/<size>-av1` track naming, codec fallback preference, and `moq transcode` CLI syntax.
4. **Cross-package FFI sync (`AGENTS.md`)**:
   - Add `MoqVideoCodec::av1()` in `rs/moq-ffi/src/video.rs` and mirror it across every binding and ergonomic wrapper (`py/moq-rs`, `go`, `swift`, `kt`, `c`, `cpp`, etc.), running `just test interop --all`.
5. **Hardware validation**:
   - Verify decoded pixels, `av01` catalog config, sequence header repetition on keyframes, forced cuts, drain, and clean refusal on non-Ada hardware. Lack of suitable Ada hardware leaves this unverified, not complete.

Public API: additive (`moq_video::encode::Codec::Av1`, `MoqVideoCodec::av1()` + binding wrappers). Wire: existing `av01` codec signaling.

## Hosts

- linux - NVENC backend is Linux-only

## Required

- [An Ada NVIDIA GPU is available](/quest/0.22.x/ada-gpu.md) - Ada+ hardware to verify AV1 NVENC encoding
- [Same-resolution codec compatibility rungs and framerate halving in moq-transcode](/quest/0.22.x/transcode-broadcast/video-codec-and-fps.md) - per-rung `codec` selection (in flight in PR #12377)

## Related

- [VA-API AV1 encoding](/quest/0.22.x/av1-encode/vaapi.md) - sibling backend; shares the `Codec::Av1` surface
- [GPU CI](/quest/m3/gpu-ci.md) - current NVIDIA runner is an RTX 3070 Ti without AV1 NVENC
- [#12147](https://github.com/moq-dev/moq/issues/12147) - epic closes once both NVENC and VA-API AV1 land
