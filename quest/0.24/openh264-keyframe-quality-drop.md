# [S] Shrink OpenH264 periodic keyframe quality drop on high motion

## Goal

The `zoom` 720p quality drop shrinks and its budget ceiling is lowered, with
the bitrate cap still held.

Non-goals: raising the bitrate cap, disabling frame skipping by default, or
changing hardware backends.

## Plan

On `zoom` 720p (high motion across the whole frame), OpenH264 overspends on
periodic keyframes and then drops quality and skips frames to pay for them.
[moq-dev/moq#13566](https://github.com/moq-dev/moq/pull/13566) fixed cold-start
pops through first-picture rehearsal (`Openh264::measure`), leaving the periodic
keyframe pop as the loosest ceiling in `test/video-quality/budgets.json`
(`ubuntu-24.04-arm`: `vmaf_pop: 14.1` on `encode/openh264/zoom` and
`transcode/openh264/zoom/720p`, `vmaf_dip: 16.3` on `fetch`/`splice`, and
`vmaf_dip: 14.1` on `resubscribe`).

This experiment is bounded and self-deleting if the harness shows no net gain:

- In `rs/moq-video/src/encode/backend/openh264.rs`, try temporarily raising the
  quantizer floor (`SEncParamExt::iMinQp`, default `MIN_QP = 22`) on periodic
  keyframes while still respecting any tighter caller-configured `Config::qp`,
  then restoring the floor on the next P-frame.
- Watch for mid-stream rate-control resets: `openh264-sys2` exposes `iMinQp`
  only through `ENCODER_OPTION_SVC_ENCODE_PARAM_EXT` (`read_params` /
  `set_option`), which invokes `WelsEncoderParamAdjust` and may reset rate
  control or frame counters when parameters change. Verify directly on the live
  encoder that toggling `iMinQp` does not reset rate control, break
  `quality_under_a_cap`, or perturb `the_opening_keyframe_matches_a_later_one`
  and `measuring_the_first_picture_skips_no_frames`.
- Measure with `just test video-quality --clips zoom` first, then run the full
  OpenH264 corpus (`just test video-quality --enforce --host ubuntu-24.04-arm`)
  to confirm no regression on other clips or bitrate caps.
- If `zoom` 720p's `vmaf_pop` / `vmaf_dip` drops meaningfully with the bitrate
  cap held and no other clip regressing, lower the `zoom` ceilings in
  `test/video-quality/budgets.json` via
  `just test video-quality --measure <run>/summary.json --host ubuntu-24.04-arm`
  and update the `#13587` note in `test/video-quality/README.md`.
- If mid-stream quantizer changes reset rate control or the harness shows no
  gain without hurting other clips or the cap, delete this quest without landing
  a workaround and record the measurements in the PR.

Public API: none. Wire: none.

## Hosts

- linux - `test/video-quality/budgets.json` targets `ubuntu-24.04-arm`
- aarch64 - FFmpeg's `zoom` source differs on `x86_64`, so `budgets.json` comparisons require `aarch64`

## Closes

- [#13587](https://github.com/moq-dev/moq/issues/13587)
