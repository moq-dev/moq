# [M] NVENC AV1 encoding and shared Codec::Av1 surface

## Goal

`moq-video` encodes AV1 through NVENC (`NV_ENC_CODEC_AV1_GUID`) where the queried NVIDIA device and driver support it (Ada+) with AV1 sequence header OBUs repeated on every keyframe for late joiners, `moq-transcode` supports AV1 rungs, `moq-ffi` and all language wrappers expose AV1 encoding, and unsupported hardware refuses AV1 cleanly so `Backend::Auto` falls through.

## Plan

Unparked 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12147](https://github.com/moq-dev/moq/issues/12147)): ✅ split NVENC AV1 and VA-API AV1 into separate quests so NVENC does not block on upstream `kodecs-vaapi` and VA-API does not block on an Ada GPU. VA-API landed first and shipped the shared `Codec::Av1` surface.

Guidance:

1. **Shared AV1 surface**: already landed with the VA-API backend (`Codec::Av1`, `encode::Publisher`, transcode rungs, `MoqVideoCodec::av1()` and the wrappers). NVENC refuses AV1 at open through `backend::refuse_codec`; replace that, and list `Codec::Av1` on its `Candidate`.
2. **NVENC AV1 backend (`rs/moq-video/src/encode/backend/nvenc.rs`)**:
   - Wire `Codec::Av1 => NV_ENC_CODEC_AV1_GUID` (already exported by `kodecs_nvenc::sys::guid`) and AV1 profile/config setup while keeping `libnvidia-encode.so` runtime-loaded.
   - Configure NVENC to repeat the Sequence Header OBU on every keyframe (matching `repeatSPSPPS` for H.264/H.265) and honor `FORCEIDR` for requested cuts so mid-stream late joiners can decode from any group.
   - Query AV1 capability at probe/construction and refuse cleanly on pre-Ada devices (such as Ampere RTX 3070 Ti).
3. **Quantizer and size**: `Qp` stays on the H.264 0-51 scale; share VA-API's `qindices` mapping rather than adding a second one. If NVENC cannot code a size, settle on the nearest one below through `Backend::size` when `Config::resize` is set, as VA-API does.
4. **Hardware validation**:
   - Verify decoded pixels, `av01` catalog config, sequence header repetition on keyframes, forced cuts, drain, and clean refusal on non-Ada hardware. Lack of suitable Ada hardware leaves this unverified, not complete.

Public API: none. Wire: existing `av01` codec signaling.

## Hosts

- linux - NVENC backend is Linux-only

## Required

- [An Ada NVIDIA GPU is available](/quest/parked/ada-gpu.md) - Ada+ hardware to verify AV1 NVENC encoding

## Related

- [GPU CI](/quest/0.24/gpu-ci.md) - current NVIDIA runner is an RTX 3070 Ti without AV1 NVENC
- [#12147](https://github.com/moq-dev/moq/issues/12147) - epic closes once NVENC AV1 lands too
