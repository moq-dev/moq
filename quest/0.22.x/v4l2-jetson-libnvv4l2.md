# [L] Drive Jetson libnvv4l2/NVMM hardware codecs in moq-video's v4l2 backend

## Goal

`moq-video`'s existing `v4l2` backend detects and drives NVIDIA Jetson `libnvv4l2`/NVMM hardware codec devices (`/dev/v4l2-nvdec`, `/dev/v4l2-nvenc`) alongside standard kernel V4L2 M2M devices, keeping decode, scale, and encode off the CPU while keeping standard Linux ARM64 builds portable without build-time Jetson headers or shared library linkage.

Non-goals: adding a separate `jetson` backend variant or feature flag, or routing Jetson through `moq-gst`.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12148](https://github.com/moq-dev/moq/issues/12148)): ✅ extend the existing `v4l2` backend in `moq-video` with runtime-loaded `libnvv4l2` support (rejected: separate feature-gated `jetson` backend; closing and routing Jetson users to `moq-gst`).

Context from [#12148](https://github.com/moq-dev/moq/issues/12148):
- Desktop NVIDIA Video Codec SDK (`nvdec`/`nvenc`) fails on Jetson (`CUDA_ERROR_INVALID_DEVICE` / `UnsupportedDevice`).
- On JetPack 7 (L4T r39.2, Orin NX), `/dev/v4l2-nvenc` and `/dev/v4l2-nvdec` are char device `1,3` (like `/dev/null`), where only userspace `libnvv4l2` (`v4l2_open`, `v4l2_ioctl`, `v4l2_mmap`, `v4l2_munmap`, `v4l2_close`) routes ioctls to the hardware; raw kernel ioctls in `rs/moq-video/src/v4l2.rs` cannot reach them.

Guidance:

1. **Runtime loader in `rs/moq-video/src/v4l2.rs`**:
   - Dynamically `dlopen` `libnvv4l2.so` (and `libnvbufsurface.so` / `libnvbufsurftransform.so` for NVMM DMA-BUF and VIC scaling) at runtime, matching `moq-video`'s runtime-loaded backend pattern (`nvenc`, `vaapi`) so standard `v4l2`-enabled Linux ARM64 builds need no Jetson SDK headers at build time and carry no `NEEDED libnvv4l2`.
   - Abstract the V4L2 fd operations in `rs/moq-video/src/v4l2.rs` behind kernel syscalls vs `libnvv4l2` dispatch when `/dev/v4l2-nvdec` / `/dev/v4l2-nvenc` are probed and `libnvv4l2` loads; fall back cleanly to standard kernel V4L2 M2M (e.g., Pi 4 `bcm2835-codec`) when absent. Note that [Adopt kodecs-v4l's safe listing, capture, and M2M codec APIs](/quest/0.22.x/kodecs-apis/v4l2.md) (upstream `moq-dev/kodecs` `quest/m2/kodecs-v4l/`) moves kernel V4L2 M2M out of `rs/moq-video/src/v4l2.rs` into `kodecs-v4l` with `sys`/`v4l2` private; if that quest lands first, implement the Jetson `libnvv4l2`/NVMM dispatch either upstream in `kodecs-v4l` (filing an issue there first) or in a dedicated Jetson `libnvv4l2` module in `moq-video` alongside `kodecs-v4l` kernel M2M.
2. **Codecs and zero-copy NVMM pipeline**:
   - Support H.264 and H.265 decode and encode plus AV1 decode (and AV1 encode once `Codec::Av1` lands in `/quest/parked/av1-encode/README.md`) through `rs/moq-video/src/decode/backend/v4l2.rs` and `rs/moq-video/src/encode/backend/v4l2.rs`.
   - Keep decoded frames in NVMM (DMA-BUF) so decode -> VIC scale (`NvBufSurfTransform`) -> encode stay off the CPU, with CPU I420 fallback when needed.
   - Ensure `Backend::Auto` picks `v4l2` on Jetson when `/dev/v4l2-nvdec` or `/dev/v4l2-nvenc` is usable.
3. **Validation**:
   - Add unit tests on Linux (without Jetson hardware) verifying clean probe failure / fallback when `libnvv4l2` is absent, zero `NEEDED libnvv4l2` on the binary, and unchanged kernel V4L2 M2M behavior.
   - Verify end-to-end H.264/H.265/AV1 decode and H.264/H.265 encode + `moq transcode` on Jetson Orin NX hardware (the reporter `bgreenway` offered to implement and test on JetPack 7 / Orin NX). If no Jetson host is reachable from an implementing agent, split the Orin NX hardware run into a `Maintainer (PC):` wait rather than shipping unverified hardware code as complete.

Public API: none (reuses existing `Backend::Named("v4l2")` and `Backend::Auto`). Wire: none.

## Hosts

- linux - V4L2 backend is Linux-only

## Related

- [AV1 hardware encoding](/quest/parked/av1-encode/README.md) - adds `Codec::Av1` for Orin AV1 encode
- [CLI packaging](/quest/parked/cli-packaging.md) - board hardware notes in `doc/bin/cli.md`
- [Adopt kodecs-v4l's safe listing, capture, and M2M codec APIs](/quest/0.22.x/kodecs-apis/v4l2.md) - moves kernel V4L2 M2M out of `rs/moq-video/src/v4l2.rs` into `kodecs-v4l`
- [Verify V4L2 M2M codecs on a Pi 4](/quest/parked/v4l2-m2m-device.md) - standard kernel V4L2 M2M path

## Closes

- [#12148](https://github.com/moq-dev/moq/issues/12148)
