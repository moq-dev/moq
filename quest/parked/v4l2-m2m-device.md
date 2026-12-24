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
- A padded 1080p encode (such as 1920x1080 padded to 1088 rows by the driver)
  codes only the visible rows, checked during the Pi 4 run.

Fix what fails in moq-video, or record a documented limitation where the
driver cannot do it.

## Plan

Split from [moq-dev/moq#10434](https://github.com/moq-dev/moq/pull/10434),
which ships V4L2 in both libraries and exposes decoder backend selection; the
maintainer moved this verification after the 0.22.0 cut
([decision](https://github.com/moq-dev/moq/pull/10434#issuecomment-7368575789)).

Record the device, OS image, kernel, and the decoder and encoder device nodes
used. The host inventory has no ARM Linux machine, so the run needs one.

For the padded 1080p check: `rs/moq-video/src/encode/backend/v4l2.rs` negotiates
CAPTURE and OUTPUT formats without calling `kodecs_v4l::m2m::Encoder::set_crop`
(`kodecs-v4l` 0.4.0, `src/m2m/mod.rs`), so padding added by the driver (1080
rows commonly become 1088) can be coded as visible video. Wire
`encoder.set_crop(Rect::new(size.width, size.height))` after
`set_format(Queue::Output, ...)` when the negotiated raw format exceeds the
visible `size`, and verify on the Pi 4 (`bcm2835-codec`) what the driver
returns (handling adjusted crop rectangles or `ENOTTY` safely instead of
blindly refusing mismatches without hardware verification) and that the encoded
1080p stream decodes/signals 1080 visible rows rather than 1088.

## Hosts

- linux

## Waiting

- Maintainer (PC): provide a Raspberry Pi 4 reachable over SSH with the packaged aarch64 Linux libraries' dependencies installed; verify with `v4l2-ctl --list-devices` listing the `bcm2835-codec` decoder and encoder.

## Closes

- [#13517](https://github.com/moq-dev/moq/issues/13517)

## Related

- [Ship capture and playback](/quest/parked/cli-packaging.md) - also checks 1080p V4L2 M2M encode on Pi 4
