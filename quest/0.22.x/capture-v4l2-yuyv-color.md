# [S] Parse V4L2 YUYV colorspace metadata in moq-video

## Goal

Parse V4L2 YUYV colorspace, YCbCr encoding, and quantization metadata from the negotiated `kodecs_v4l::Format` in `rs/moq-video/src/capture/v4l2.rs` and label converted frames with `I420::with_color`, reusing PipeWire's camera color normalization policy so UVC webcams reporting BT.601 or full-range YUYV (including BT.601 matrix with BT.709 primaries) decode with accurate colors and never break VA-API.

Non-goals: hardware capture PTS mapping or clock-slew changes (owned by [capture-hardware-pts.md](/quest/0.22.x/capture-hardware-pts.md)), or MJPEG colorspace changes (`I420::from_mjpeg` already handles JPEG).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14158](https://github.com/moq-dev/moq/issues/14158)):
- ✅ **Split V4L2 YUYV colorspace parsing into its own `[S]` quest waiting on `kodecs-v4l`:** `kodecs-v4l = "0.4.0"` (`Cargo.toml:136`) drops `v4l2_pix_format.{colorspace, ycbcr_enc, quantization}` in `Format::from_raw`, so this waits on an upstream `moq-dev/kodecs` release preserving those fields.
- ✅ **Reuse PipeWire's camera color normalization policy (`rs/moq-video/src/capture/pipewire.rs:1622-1670`)** so UVC webcams reporting BT.601 matrix with BT.709 primaries do not break VA-API.

Verified state on `main`:
- `Cargo.toml:136` pins `kodecs-v4l = "0.4.0"`, whose `Format` only exposes `width`, `height`, `fourcc`, `stride`, and `size`.
- `rs/moq-video/src/capture/v4l2.rs:339-342` converts `Source::Yuyv` via `I420::from_yuyv(...)` leaving `color: None`, causing 720p/1080p UVC webcams outputting BT.601 or full-range (`V4L2_QUANTIZATION_FULL_RANGE` / `V4L2_COLORSPACE_JPEG`) YUYV to fall back to BT.709 Limited under `Color::infer`.
- `rs/moq-video/src/frame.rs:909` already provides `I420::with_color(self, color: Color) -> Self`.
- `rs/moq-video/src/capture/pipewire.rs:1622-1670` (`color_from_pipewire` and `validate_pipewire_description`) defines the camera normalization policy: derive `Matrix` (`BT.709` / `BT.601`, inferring from size when unknown) and `Range` (`Limited` / `Full`), and accept cameras pairing BT.601 matrix with BT.709 primaries without rejecting them or emitting pairings VA-API refuses.

Implementation guidance:
- Once upstream `moq-dev/kodecs` releases a `kodecs-v4l` version exposing `colorspace`, `ycbcr_enc`, and `quantization` on `Format` (populated in `Format::from_raw`), bump `kodecs-v4l` in `Cargo.toml` and update lockfiles / `rs/Cargo.nix`.
- In `rs/moq-video/src/capture/v4l2.rs`, resolve `Option<Color>` from the negotiated `Format`'s colorspace, YCbCr encoding, and quantization fields (storing it on `Camera`), following the same SDR camera normalization policy as `rs/moq-video/src/capture/pipewire.rs:1622-1670`:
  - Map `V4L2_COLORSPACE_JPEG` to BT.601 Full, `V4L2_COLORSPACE_REC709` / `V4L2_YCBCR_ENC_709` to BT.709, `V4L2_COLORSPACE_SMPTE170M` / `V4L2_YCBCR_ENC_601` to BT.601, and `V4L2_QUANTIZATION_FULL_RANGE` / `LIM_RANGE` to `Range::Full` / `Range::Limited` (defaulting per V4L2 spec when `DEFAULT` / `0`).
  - Keep classic SDR pairings so UVC webcams advertising BT.601 matrix with BT.709 primaries normalize cleanly for VA-API.
  - Return `None` when all fields are default/unknown so `Color::infer` continues to apply.
- On `Source::Yuyv` in `Camera::read` (`v4l2.rs:339-342`), apply `i420.with_color(color)` when `self.color` is `Some(color)`.
- Add unit tests in `rs/moq-video/src/capture/v4l2.rs` covering `V4L2_COLORSPACE_JPEG` (BT.601 Full), BT.601 Limited, BT.709 Limited, BT.601 matrix with BT.709 primaries, and default/unknown metadata.
- Run `just check`.

Public API: none. Wire: none.

## Waiting

- moq-dev/kodecs: release `kodecs-v4l` with `v4l2_pix_format` colorspace, YCbCr encoding, and quantization fields preserved in capture `Format::from_raw` (check `moq-dev/kodecs` / crates.io for a release above `0.4.0`)

## Related

- [#14158](https://github.com/moq-dev/moq/issues/14158) - parent capture timing and colorspace issue (closed by [capture-hardware-pts.md](/quest/0.22.x/capture-hardware-pts.md))
- [Preserve hardware capture PTS on macOS and PipeWire in moq-video](/quest/0.22.x/capture-hardware-pts.md) - sibling quest split from #14158
