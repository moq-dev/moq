# [S] Encode AV1 on a Jetson Orin through the v4l2 backend

## Goal

`moq-video`'s `v4l2` backend encodes AV1 on a Jetson Orin, passing a round trip on the board beside the H.264 and H.265 ones, and refuses AV1 on a Jetson without the encoder (Xavier).

Non-goals: adding a separate `jetson` backend variant or feature flag, or routing Jetson through `moq-gst`.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12148](https://github.com/moq-dev/moq/issues/12148)): ✅ extend the existing `v4l2` backend in `moq-video` with runtime-loaded `libnvv4l2` support (rejected: separate feature-gated `jetson` backend; closing and routing Jetson users to `moq-gst`).

H.264, H.265 and AV1 decode, VIC scaling in NVMM, and H.264 and H.265 encode landed in [moq-dev/moq#12900](https://github.com/moq-dev/moq/pull/12900). `Codec::Av1` landed with the VA-API encoder.

- Add the AV1 output format and controls to `rs/moq-video/src/encode/backend/v4l2.rs`, with a round trip in `a_jetson_round_trips_each_codec`.
- `libnvv4l2` runs only on a board. `bgreenway` has run the backend's tests on an Orin NX (JetPack 7) and can be asked on the pull request.

Public API: none (reuses `Backend::Named("v4l2")` and `Codec::Av1`). Wire: none.

## Hosts

- linux - V4L2 backend is Linux-only

## Closes

- [#12148](https://github.com/moq-dev/moq/issues/12148)

## Related

- [AV1 hardware encoding](/quest/parked/av1-encode/README.md) - the other AV1 encoders
- [CLI packaging](/quest/parked/cli-packaging.md) - board hardware notes in `doc/bin/cli.md`
- [Adopt kodecs-v4l's safe listing, capture, and M2M codec APIs](/quest/0.22.x/kodecs-apis/v4l2.md) - moves the kernel V4L2 codecs out of `rs/moq-video/src/v4l2.rs`, keeping the Jetson layer
- [Verify V4L2 M2M codecs on a Pi 4](/quest/parked/v4l2-m2m-device.md) - standard kernel V4L2 M2M path
