# [M] VA-API AV1 encoding

## Goal

`moq-video`'s VA-API backend encodes AV1 (`VAProfileAV1Profile0`) via `kodecs-vaapi` with sequence header OBUs repeated on every keyframe for late joiners, `moq-transcode` supports AV1 rungs on VA-API hosts (Intel Arc / Meteor Lake+, AMD RDNA3+), and devices lacking VA-API AV1 encode refuse cleanly so `Backend::Auto` falls through.

## Plan

Planned 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12147](https://github.com/moq-dev/moq/issues/12147)): ✅ split VA-API AV1 from NVENC AV1 so VA-API gates only on upstream `kodecs-vaapi` AV1 encode support (`moq-dev/kodecs#358`) and not on Ada NVIDIA hardware. Whichever of `vaapi.md` or `nvenc.md` lands first ships the shared `Codec::Av1` / `encode::Publisher` / `moq-ffi` / `moq-transcode` surface; the second reuses it.

Guidance:

1. Bump `kodecs-vaapi` in `Cargo.toml` / `Cargo.lock` once [moq-dev/kodecs#358](https://github.com/moq-dev/kodecs/issues/358) publishes VA-API AV1 encode support, and run `just rs cargo-nix`.
2. Wire `Codec::Av1` in `rs/moq-video/src/encode/backend/vaapi.rs` and `rs/moq-video/src/frame/vaapi.rs` device selection:
   - Keep `libva` runtime-loaded with zero build-time `NEEDED libva`.
   - Preserve both GPU DMA-BUF (direct NV12 and VPP convert/scale) and CPU NV12 upload paths.
   - Verify sequence header OBUs repeat on every keyframe (including forced cuts) and `probe()` / `open()` refuse cleanly when the render node lacks `VAProfileAV1Profile0` encode.
3. If `nvenc.md` has not yet landed the shared `Codec::Av1` surface, include `moq_video::encode::Codec::Av1`, `encode::Publisher` AV1 arm (`moq_mux::codec::av1`), `moq-transcode` AV1 rungs, and `moq-ffi` `MoqVideoCodec::av1()` + all binding wrappers (running `just test interop --all`).
4. Validate on VA-API AV1-capable hardware (Intel Arc / Meteor Lake+ iHD or AMD RDNA3+ radeonsi): decoded pixels, `av01` catalog config, keyframe sequence headers, DMA-BUF + CPU paths, and clean refusal on pre-AV1 VA-API devices.

Public API: additive (`Codec::Av1` and `MoqVideoCodec::av1()` + wrappers if not already landed by `nvenc.md`). Wire: existing `av01` codec signaling.

## Hosts

- linux - VA-API backend is Linux-only

## Waiting

- moq-dev/kodecs: [moq-dev/kodecs#358](https://github.com/moq-dev/kodecs/issues/358) lands and publishes a `kodecs-vaapi` release with `VAProfileAV1Profile0` hardware encoding and per-keyframe sequence header OBUs.

## Required

- [Same-resolution codec compatibility rungs and framerate halving in moq-transcode](/quest/0.22.x/transcode-broadcast/video-codec-and-fps.md) - per-rung `codec` selection (in flight in PR #12377)

## Related

- [NVENC AV1 encoding](/quest/0.22.x/av1-encode/nvenc.md) - sibling backend; shares the `Codec::Av1` surface
- [#12147](https://github.com/moq-dev/moq/issues/12147) - epic closes once both NVENC and VA-API AV1 land
