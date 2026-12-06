# [M] An encode setting rules out rate-control frame drops

## Goal

`encode::Config::frame_drops: FrameDrops` (`Allowed`, the default, or
`Never`) controls whether an encoder's rate control may skip a frame. Under
`Never` every submitted frame yields an access unit and the bitrate cap
becomes the quantizer's target, which the stream may overshoot; the catalog
keeps advertising the cap, documented as a target under `Never`.
`Applied::frame_drops` reports what the backend confirmed. `Never` is a
guarantee: a backend that can't confirm it refuses to open, so `Auto` falls past it to
one that can (OpenH264 when its feature is on), `Hardware` falls past it only
to other hardware and fails when none confirms (on Android, where MediaCodec
refuses, `Hardware` with `Never` fails), and an explicitly named one fails
with the reason.

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[#10105](https://github.com/moq-dev/moq/issues/10105)):

- ✅ `Never` refuses unconfirmed backends at open: `Auto` falls back to a
  confirming backend, and an explicitly chosen one errors (rejected: the
  reporter's best effort, an `Applied::frame_drops: Option<FrameDrops>` and
  no refusal at open, matching `Config::preset`). A guarantee that holds only
  if the caller checks `applied()` isn't one, and the supported path is
  chosen at setup.
- ✅ No `Encoder::dropped()` counter for now: tests check 1:1 frame counts
  instead, and a counter, if a caller ever needs one, belongs on a stats
  struct (rejected: a counter across all backends, which first needs
  MediaCodec's and Media Foundation's pending-frame bookkeeping fixed). Skips
  before the encoder already count in `stats().skipped`.
- ✅ `FrameDrops { Allowed, Never }`, as the issue named it (rejected:
  `RateControl`, which `kodecs_vaapi::encode::RateControl` and CBR/VBR already
  use).

Per backend (`rs/moq-video/src/encode/backend/`), checked against `main`:

- OpenH264: `EncoderConfig::skip_frames(false)` under `Never` (it leaves
  `bEnableFrameSkip` on today). Confirms.
- VideoToolbox: under `Never`, drop `DataRateLimits` from `set_rate` and
  keep `AverageBitRate`; `Allowed` keeps both, at open and on bitrate
  updates. Confirms. Its tests show the cost: an average alone ran to
  720 kbit/s under a 250 kbit/s cap.
- V4L2: set `V4L2_CID_MPEG_VIDEO_FRAME_SKIP_MODE` to disabled (kodecs-v4l
  has the constant). A driver without the control, or that refuses it,
  can't confirm, so it refuses to open under `Never`.
- VAAPI (`disable_frame_skip` already set) and NVENC (synchronous, one access
  unit per frame) confirm unchanged.
- Media Foundation and MediaCodec can only request it, so they refuse to open
  under `Never`.
- Refuse inside each backend's open, as any other refusal: `backend::select`
  then falls past it for `Auto` and `Hardware`, names its reason among the
  hardware it fell past, and fails a `Named` request with it.
- Agent's recommendation for `Applied::frame_drops`: a plain `FrameDrops`,
  `Never` whenever the backend confirms it (NVENC and VAAPI under `Allowed`
  too). Since `Never` never opens unconfirmed, no `Option` is needed.
- OpenH264's cut on a skipped frame (still on `main`): `encode` calls
  `force_intra_frame()` on a cut, and when rate control skips that frame
  (an empty bitstream) nothing carries the cut, against `Backend::encode`'s
  contract that a backend dropping a frame carries its cut to the next one.
  Fix it here, as MediaCodec's `keyframe_pending` does, unless openh264's
  forced IDR provably survives a skip.
- Tests: on each confirming backend a host can run, a cap tight enough that
  `Allowed` drops frames (OpenH264's `quality_under_a_cap` shows it skips in
  bursts) yields exactly one access unit per frame under `Never`. `select`
  tests with the probe backends: an unconfirmed candidate is passed over
  under `Auto` and fails under `Named`. On Android (`just rs android-test`),
  `Auto` with `Never` opens OpenH264 rather than MediaCodec, and `Hardware`
  with `Never` fails naming MediaCodec's refusal.

Public API: additive. New `encode::FrameDrops` (`#[non_exhaustive]`),
`Config::frame_drops`, and `Applied::frame_drops`; both structs are already
`#[non_exhaustive]`. Wire: none.

## Related

- [MediaCodec input wait](/quest/m3/video-frame-drops/mediacodec-input.md) - the throughput drop this setting can't reach
- [MediaCodec resume after flush](/quest/m3/mediacodec-resume-after-flush.md) - the same backend's encode path
- [#10105](https://github.com/moq-dev/moq/issues/10105) - the request, closed by the epic
