# [M] Hold Intel iHD H.264 keyframe quality and waking bitrate, then retry rehearsal

## Goal

Intel iHD H.264 keyframes hold quality in high motion while `moq-video`'s
`a_still_scene_turning_busy_holds_the_bitrate` still passes (worst second within
2.6 Mbit/s at a 2 Mbit/s target), and first-picture rehearsal is retried on iHD
H.264 so cold starts match a running encoder without breaking that bitrate bound.

Non-goals: regressing AMD `radeonsi`'s `RateControl::Constant` (`VA_RC_CBR`)
path, changing H.265/AV1 behavior unless required by a shared fix, or breaking
public `moq-video` APIs.

## Plan

Combines the original Intel iHD waking-peak failure from
[moq-dev/moq#9367](https://github.com/moq-dev/moq/pull/9367) with iHD H.264
high-motion keyframe quality and first-picture rehearsal
([moq-dev/moq#13586](https://github.com/moq-dev/moq/issues/13586), opened when
[moq-dev/moq#13566](https://github.com/moq-dev/moq/pull/13566) kept iHD out of
`Vaapi::rehearsal`).

- **Confirm the waking-peak baseline first**: `kodecs-vaapi` 0.7.1 (pinned in
  `Cargo.lock`) already ships `target_percentage = 90` for
  `(RateControl::Variable, Codec::H264)` from
  [moq-dev/kodecs#378](https://github.com/moq-dev/kodecs/pull/378) (measured at
  2.45 Mbit/s peak on Arrow Lake against the 2.6 Mbit/s bound). Rerun
  `a_still_scene_turning_busy_holds_the_bitrate` and `quality_under_the_bitrate`
  (`rs/moq-video/src/encode/backend/vaapi.rs`) on `desktop` (Arrow Lake, iHD)
  with the flake's `libva` and `intel-media-driver`:
  `LD_LIBRARY_PATH=<libva>/lib LIBVA_DRIVERS_PATH=<intel-media-driver>/lib/dri cargo test -p moq-video --features vaapi,openh264 a_still_scene_turning_busy -- --nocapture`,
  confirming no `skipping: no VA-API H264 encoder` line (the test passes when no
  encoder is found).
- **Avoid already-disproven leads**:
  - Prior `kodecs-vaapi` testing (`moq-dev/kodecs#341`/`#378`) observed
    byte-identical iHD H.264 output across `HRD_FRAMES`,
    `RATE_CONTROL_WINDOW_MS`, and `rc_flags.frame_tolerance_mode` 0/1
    (`frame_tolerance_mode = 2` broke QP ceilings and H.265 buffer mapping);
    confirm before relying on HRD sizing.
  - `VAEncMiscParameterTypeMaxFrameSize` shrinks IDRs (the wrong direction for
    keyframe quality) without bounding the waking burst (`kodecs-vaapi`
    `src/encode.rs`).
  - `kodecs-vaapi`'s `MAX_QP` docs note that a lower QP ceiling steadies iHD
    H.264 IDRs at the cost of overshooting the bitrate under congestion;
    measure high-motion keyframe quality alongside `quality_under_the_bitrate`
    and `a_still_scene_turning_busy_holds_the_bitrate` before settling on any
    ceiling or rate-control change.
- **Place the fix at the right layer**:
  - Inspect `rs/moq-video/src/encode/backend/vaapi.rs` (`Vaapi::new` QP/config
    setup, `Vaapi::rehearsal`, and the rate-control tests) alongside
    `kodecs-vaapi` (`src/encode.rs`). If the root fix belongs in `kodecs-vaapi`,
    file and land it in `moq-dev/kodecs`, release, and bump `kodecs-vaapi` here
    rather than working around it in `moq-video`.
  - Widen `a_still_scene_turning_busy_holds_the_bitrate`'s bound only if a
    measurement proves iHD cannot hold it under any setting the encoder can
    send, recording that measurement in the test comment.
- **Retry first-picture rehearsal on iHD H.264**:
  - `Vaapi::rehearsal` (`rs/moq-video/src/encode/backend/vaapi.rs`) currently
    returns `None` for iHD (`RateControl::Variable`) because flat rehearsal
    pictures previously pushed iHD H.264 over the waking bitrate bound.
  - Once iHD H.264 keyframes hold quality and waking bitrate passes, retry
    enabling `Vaapi::rehearsal` for iHD H.264 and verify both
    `a_still_scene_turning_busy_holds_the_bitrate` and
    `radeonsi_opens_like_a_running_encoder`
    (`rs/moq-video/src/encode/backend/vaapi/vaapi_gpu.rs`) on `desktop`. Keep
    rehearsal off for iHD only if measurements still show a waking-bound
    regression, recording the measured numbers in `vaapi.rs`.

Public API: none. Wire: none.

## Hosts

- linux - needs an Intel GPU with iHD, such as `desktop`'s Arrow Lake

## Closes

- [#13586](https://github.com/moq-dev/moq/issues/13586)
