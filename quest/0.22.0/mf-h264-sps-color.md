# [S] Declare color space in Media Foundation H.264 SPS

## Goal

Media Foundation H.264 always declares `Config::color` in its SPS, adding it
when the driver leaves it out.

Non-goals: H.265 VUI rewriting, converting pixels to match a driver's assumed
color space, or changing public `moq-video` APIs.

## Plan

Reverses the unattended decision in
[moq-dev/moq#11806](https://github.com/moq-dev/moq/pull/11806) that treated
Media Foundation color attributes as driver-request only.
`MediaFoundation::set_color` (`rs/moq-video/src/encode/backend/mediafoundation.rs`)
stamps `Config::color` onto the input and output media types, and scaled
renditions (`rs/moq-video/src/encode/rendition.rs`,
`rs/moq-transcode/src/rung.rs`) keep their source color across height
boundaries where `Color::infer` guesses differently. Intel Quick Sync's H.264
MFT ignores those attributes and emits an untagged SPS, leaving players to guess
from the frame height.

- **Rewrite untagged H.264 SPS NALs in `MediaFoundation::process_output`**:
  - When `self.codec == Codec::H264` and an output Annex-B access unit contains
    an SPS NAL unit (type 7), inspect it with `kodecs_h264::split_annex_b` and
    `kodecs_h264::Sps::parse` (`kodecs-h264` 0.6.1 is already an unconditional
    dependency of `moq-video`; see the rewrite helper in
    `rs/moq-video/src/decode/backend/kodecs_h264/test.rs`).
  - Leave non-SPS access units untouched without allocating, and leave an SPS
    untouched when its `vui.video_signal.colour` already carries a complete
    description (no unspecified `2` code points, matching `declared_color` in
    `rs/moq-video/src/encode/backend/mod.rs`) that agrees with `self.color`
    (treating BT.601 matrix `5` and `6` as equivalent, matching
    `Color::from_code_points`).
  - Otherwise, populate `sps.vui` (preserving any existing `Vui` fields such as
    timing, aspect ratio, HRD, and bitstream restriction) with
    `VideoSignal { video_format, full_range, colour }` from
    `self.color.code_points()` (enable `Color::code_points` on
    `target_os = "windows"` in `rs/moq-video/src/color.rs`) and
    `self.color.range == Range::Full` (preserving `video_format` if present,
    else `5` for unspecified). Re-encode the SPS with
    `kodecs_h264::Sps::write(nal[0] >> 5, &mut out)` and copy all other NAL
    units unchanged.
  - Keep the pure Annex-B SPS rewrite helper returning `Result` so unit tests
    assert exact success and failure behavior.
  - Cache the last raw SPS NAL and its outcome (rewritten NAL or pass-through)
    so repeated IDRs do not reparse, re-encode, or re-warn on the same SPS. If
    `Sps::parse` or `Sps::write` fails in `MediaFoundation::process_output`,
    log `tracing::warn!` once per distinct raw SPS (including `self.mft` and
    the error), cache the raw SPS as pass-through, and emit the access unit
    unchanged.
  - Update the `MediaFoundation::set_color` doc comment in
    `rs/moq-video/src/encode/backend/mediafoundation.rs` to reflect that H.264
    fills in omitted VUI color tags when the SPS parses.
  - Update the `Config::color` doc comment in
    `rs/moq-video/src/encode/encoder.rs` (lines 418-420) alongside
    `MediaFoundation::set_color` so it notes that Media Foundation H.264 fills
    in omitted VUI color while H.265 remains driver-dependent.
- **Verify**:
  - Add cross-platform unit tests for the pure Annex-B SPS rewrite helper:
    SPS without VUI, SPS with VUI (verifying non-color fields survive) and no
    `video_signal`, SPS with unspecified (`2`) code points, an already-tagged
    SPS left byte-identical, and an unparseable SPS returning `Err`, checking
    output through `declared_color` and `kodecs_h264::Sps::parse`.
  - Remove the `if backend == "openh264"` exemptions in
    `rs/moq-video/src/encode/encoder.rs`
    (`wgc_nv12_encodes_with_matching_color_on_gpu_and_software`) and
    `rs/moq-video/src/capture/wgc/native.rs` so Media Foundation is held to the
    same `declared_color` check.
  - Add a Media Foundation H.264 test in
    `rs/moq-video/src/encode/backend/mediafoundation/tests.rs` encoding
    non-inferred spaces (such as SD-sized BT.709 and full-range), asserting
    `declared_color` and decoded pixels on `windows` against both the default
    MFT and Intel Quick Sync (`Config::adapter_luid`).

Public API: none. Wire: none.

## Hosts

- windows - Intel Quick Sync Media Foundation H.264

## Closes

- [#13590](https://github.com/moq-dev/moq/issues/13590)

## Related

- [Fix Media Foundation H.264 exceeding bitrate cap on dual-GPU Windows hosts](/quest/parked/mf-h264-bitrate-cap.md) - dual-GPU `windows` host setup and Intel Quick Sync `adapter_luid` pinning
