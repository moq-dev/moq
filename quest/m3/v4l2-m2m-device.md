# [S] Verify V4L2 M2M codecs on a Pi 4

## Goal

The packaged Linux `moq-ffi` and `libmoq` libraries encode and decode H.264
through V4L2 M2M on a Raspberry Pi 4, verified on the device:

- H.264 encode and decode round-trip through the packaged libraries with the
  `v4l2` backend named, and automatic selection picks it.
- V4L2 and OpenH264 decode latency is measured on the same 720p30 stream, and
  the docs' advice to select software decoding for low-latency playback holds
  or is corrected.
- On a driver without `V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME`, a requested cut
  still starts groups on the configured GOP boundaries.

Fix what fails in moq-video, or record a documented limitation where the
driver cannot do it.

## Plan

Split from [moq-dev/moq#10434](https://github.com/moq-dev/moq/pull/10434),
which ships V4L2 in both libraries and exposes decoder backend selection; the
maintainer moved this verification after the 0.22.0 cut
([decision](https://github.com/moq-dev/moq/pull/10434#issuecomment-7368575789)).

Record the device, OS image, kernel, and the decoder and encoder device nodes
used. The host inventory has no ARM Linux machine, so the run needs one.

## Hosts

- linux

## Waiting

- Maintainer (PC): provide a Raspberry Pi 4 reachable over SSH with the packaged aarch64 Linux libraries' dependencies installed; verify with `v4l2-ctl --list-devices` listing the `bcm2835-codec` decoder and encoder.
