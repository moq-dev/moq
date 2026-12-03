# [S] Ship V4L2 in the Linux binding libraries

## Goal

The Linux UniFFI and C release libraries include V4L2 memory-to-memory (M2M)
hardware support for H.264 encode and decode. Automatic backend selection
still reaches OpenH264 when no hardware codec is available.

## Plan

[Maintainer decision](https://github.com/moq-dev/moq/pull/10381#issuecomment-7366278171):
✅ enable V4L2 in both Linux artifacts to match moq-video's hardware codec
support (rejected: keeping the current binding codec sets).

[Maintainer decision](https://github.com/moq-dev/moq/pull/10434#issuecomment-7366977380):
✅ expose decoder backend selection through UniFFI, C, and the language
wrappers so latency-sensitive subscribers can select OpenH264 (rejected:
keeping automatic selection as the only option).

- Add `v4l2` to the explicit `moq-video` dependency features in `moq-ffi`
  and `libmoq`. Retain the release builds' OpenH264 fallback and regenerate
  the Nix Cargo plan. The generated C archive uses the `moq-ffi` native input.
- Exercise H.264 encode and decode through consumers of the packaged Linux
  libraries on a V4L2 M2M device. Compare V4L2 and OpenH264 decode latency
  for the same 720p30 stream on the Pi 4 and verify the selected policy.
- On a driver without `V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME`, request a cut and
  verify that groups still start on the driver's configured GOP boundaries.
- On a host without an M2M node or another usable H.264 hardware codec,
  verify automatic encode and decode through OpenH264 with the same packages.
  Run `just test interop --all` for the FFI change.

## Hosts

- linux - the packaged codecs use Linux V4L2 device nodes

## Related

- [Cargo feature review](/quest/m3/release/feature-flags.md) - re-checks the shipped feature sets after m2
