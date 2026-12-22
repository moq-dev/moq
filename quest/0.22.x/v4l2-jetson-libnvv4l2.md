# [S] Confirm the Jetson codecs on hardware and encode AV1 on Orin

## Goal

`moq-video`'s `v4l2` backend passes its Jetson tests on JetPack 7 (Orin NX) at the revision that merged, `Backend::Auto` falls back to software in a container that cannot reach the engines, and the backend encodes AV1 on Orin.

Non-goals: adding a separate `jetson` backend variant or feature flag, or routing Jetson through `moq-gst`.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12148](https://github.com/moq-dev/moq/issues/12148)): ✅ extend the existing `v4l2` backend in `moq-video` with runtime-loaded `libnvv4l2` support (rejected: separate feature-gated `jetson` backend; closing and routing Jetson users to `moq-gst`).

Decided 2026-12-21 (maintainer, [on moq-dev/moq#12525](https://github.com/moq-dev/moq/pull/12525#issuecomment-7934896537)): ✅ `Backend::Auto` tests the Jetson engines once per process and remembers the result (rejected: only checking that the nodes open).

H.264, H.265 and AV1 decode, VIC scaling in NVMM, and H.264 and H.265 encode landed in [moq-dev/moq#12900](https://github.com/moq-dev/moq/pull/12900). `bgreenway` ran the version in [moq-dev/moq#12525](https://github.com/moq-dev/moq/pull/12525) on a Jetson; the review fixes on top were written without one. #12900's `## Validation` lists what has not run there and the commands that cover it.

1. Fix whatever the hardware run finds.
2. Add the AV1 input format and controls to `rs/moq-video/src/encode/backend/v4l2.rs`, refusing AV1 on a Jetson without the encoder (Xavier), with a round trip beside the H.264 and H.265 ones.

Public API: none (reuses `Backend::Named("v4l2")` and `Codec::Av1`). Wire: none.

## Hosts

- linux - V4L2 backend is Linux-only

## Waiting

- bgreenway: run the Jetson tests of moq-dev/moq#12900 on JetPack 7, asked for on moq-dev/moq#12525; read the results there, or ask again

## Required

- [NVENC AV1 encoding](/quest/0.22.x/av1-encode/nvenc.md) - adds `Codec::Av1`, unless its VA-API sibling lands that first

## Closes

- [#12148](https://github.com/moq-dev/moq/issues/12148)

## Related

- [AV1 hardware encoding](/quest/0.22.x/av1-encode/README.md) - the other AV1 encoders
- [CLI packaging](/quest/m3/cli-packaging.md) - board hardware notes in `doc/bin/cli.md`
- [Verify V4L2 M2M codecs on a Pi 4](/quest/parked/v4l2-m2m-device.md) - standard kernel V4L2 M2M path
