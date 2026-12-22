# [S] Carry video rotation in fMP4 Muxer (HLS export) and mp4 Reader

## Goal

`moq_mux::container::fmp4::Muxer` carries catalog video rotation into synthesized and passed-through fMP4 init segments (so `moq-hls` exports rotated video upright, rebuilds renditions when live rotation changes, and swaps master playlist `RESOLUTION` dimensions on quarter turns) and `moq_mux::container::mp4::Reader` exposes each video track's rotation on `mp4::Track`, while keeping unrotated init bytes and URLs identical.

Non-goals: horizontal flip (tracked in [Carry horizontal video flip across moq-mux containers](/quest/0.22.x/mux-container-flip.md)), MPEG-TS, FLV, DASH-specific work, or changes to `hang::catalog::VideoConfig`.

## Plan

Imported 2026-12-22 from [#13160](https://github.com/moq-dev/moq/issues/13160).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13160](https://github.com/moq-dev/moq/issues/13160)): ✅ plan separately from [#13161](https://github.com/moq-dev/moq/issues/13161) as `[S]` waiting on [#13159](https://github.com/moq-dev/moq/pull/13159), using additive `Muxer::with_rotation(Option<f64>)` (matching `with_timescale`) and `mp4::Track::rotation: Option<f64>` (deferring flip to [#13161](https://github.com/moq-dev/moq/issues/13161)), rebuilding the HLS rendition when live rotation changes (`matches_video`), and swapping master playlist `RESOLUTION` on quarter turns (rejected: combining [#13160](https://github.com/moq-dev/moq/issues/13160) and [#13161](https://github.com/moq-dev/moq/issues/13161) into one `[M]` quest; taking `VideoProperties` on `Muxer`; dropping without a quest).

Verified locations on `origin/main` (note: `rs/moq-mux/src/container/rotation.rs`, `Rotation::from_matrix`, `Rotation::write_matrix`, and the ffmpeg rotation fixtures come from [#13159](https://github.com/moq-dev/moq/pull/13159), which is still open and not yet on `main`):

- `rs/moq-mux/src/container/fmp4/muxer.rs`: `Muxer::video` (line 70), `Muxer::with_timescale` (line 125), and `Muxer::init` (line 369; `Cmaf` passthrough via `extract_init` at lines 389-396; synthesized video track via `synthesize_video_trak` at line 404).
- `rs/moq-mux/src/container/fmp4/mod.rs`: `synthesize_video_trak` (line 671) delegates to `build_video_trak` (line 957), which leaves `tkhd.matrix` at identity.
- `rs/moq-hls/src/export/rendition.rs`: `normalize_video` (line 454), `Rendition.width` / `height` (lines 651-654), `Rendition::matches_video` (line 871), `Rendition::video` (line 1023), and `Rendition::muxer` (lines 2054-2059, calling `Muxer::video(config)?`).
- `rs/moq-hls/src/export/renditions.rs`: `Producer::sync` (line 811) checks `rendition.matches_video(config)` (line 832) to retire and hand off reconfigured renditions and builds replacements with `Rendition::video` (line 870).
- `rs/moq-hls/src/export/master.rs`: `VideoVariant` (lines 98-109) and `render_video` emitting `,RESOLUTION={width}x{height}` (lines 176-178), populated from `rs/moq-hls/src/export/mod.rs:614-620` and `rs/moq-hls/src/export/include.rs:202-208`.
- `rs/moq-mux/src/container/mp4/index.rs`: `pub struct Track` is already `#[non_exhaustive]` (lines 40-52); `declare` (lines 590-657) parses each `trak` and `Declared::present` (line 1027) constructs `Track`.

Implementation steps:

1. **Additive `fmp4::Muxer::with_rotation`**: add `Muxer::with_rotation(mut self, rotation: Option<f64>)` in `rs/moq-mux/src/container/fmp4/muxer.rs` matching `with_timescale`'s builder style (normalizing clockwise degrees the same way `#13159`'s `Rotation` / `hang` does). In `Muxer::init`:
   - For synthesized tracks (`Legacy`/`Loc`/`Raw`/`Cts`), keep unrotated output (`None` or 0 degrees) byte-identical to today; for nonzero quarter turns, apply `#13159`'s `Rotation::write_matrix` to the synthesized `trak.tkhd`.
   - For `Cmaf` passthrough tracks, follow `#13159`'s `fmp4::Export`: keep the source `tkhd.matrix` unchanged when `rotation` is `None`, and rewrite `tkhd.matrix` via `Rotation::write_matrix` only when a rotation is explicitly declared (so an unrotated catalog does not clobber a rotated CMAF init, while an explicit catalog rotation overrides it).
2. **Wire rotation through `moq-hls` export**:
   - Thread `catalog.video.rotation` (normalized to quarter turns) from `Producer::sync` (`rs/moq-hls/src/export/renditions.rs`) into `Rendition::video`, `Rendition::matches_video`, and `Rendition::muxer` (`rs/moq-hls/src/export/rendition.rs`).
   - Keep unrotated init segment bytes and URLs (`init.{hash}.mp4` and segment tags) unchanged. When live `catalog.video.rotation` changes, `matches_video` returns `false`, retiring the rendition and handing off to a replacement that builds a new `init.{hash}.mp4` with the updated `tkhd.matrix`.
   - Swap `VideoVariant` `width` and `height` on quarter turns (`90` and `270` degrees) when building HLS master playlist variants (`rs/moq-hls/src/export/mod.rs:614-620` and `rs/moq-hls/src/export/include.rs:202-208`), leaving DASH `mpd::Representation` unchanged.
3. **Additive `mp4::Track::rotation`**: add `pub rotation: Option<f64>` to `#[non_exhaustive]` `mp4::Track` in `rs/moq-mux/src/container/mp4/index.rs`. Populate it in `declare` / `Declared::present` for video tracks using `#13159`'s `Rotation::from_matrix` (`None` for upright video and audio tracks; `Some(90.0 | 180.0 | 270.0)` for nonzero quarter turns; log the existing mirrored-matrix warning until [#13161](https://github.com/moq-dev/moq/issues/13161) carries `flip`).
4. **Verify browser `tkhd` playback behavior**: before assuming browsers honor `tkhd.matrix` in fMP4 init segments over HLS/MSE, test rotated HLS playback in real browsers (hls.js in Chromium and Safari). Record observed behavior in PR validation and file a follow-up issue if a browser ignores `tkhd` rotation.

Verification:

- Unit tests for `Muxer::init` checking `tkhd.matrix` at 0, 90, 180, and 270 degrees for both synthesized and `Cmaf` passthrough video tracks (including `rotation: None` preserving a rotated `Cmaf` source matrix and unrotated synthesized init bytes/URLs staying identical).
- `moq-hls` export tests verifying a live `catalog.video.rotation` change rebuilds the rendition with a new `init.{hash}.mp4`, and verifying master playlist `RESOLUTION` swaps width/height on 90/270 and stays unchanged on 0/180 (including included broadcasts).
- `mp4::Reader` tests against `#13159`'s ffmpeg fixtures (`rs/moq-mux/src/container/rotation/test_data/rotated.mp4` and `rotated.frag.mp4`) verifying `Track::rotation`.
- Real browser HLS playback check in hls.js (Chromium, alongside `test/video/hls.browser.ts`) and Safari.

Public API: additive (`moq_mux::container::fmp4::Muxer::with_rotation` and `moq_mux::container::mp4::Track::rotation` on `#[non_exhaustive]` `Track`). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13159](https://github.com/moq-dev/moq/pull/13159) merges to `main`, landing `rs/moq-mux/src/container/rotation.rs`, `Rotation::from_matrix` / `Rotation::write_matrix`, and the ffmpeg rotation fixtures (check with `gh pr view 13159 -R moq-dev/moq --json state`)

## Closes

- [#13160](https://github.com/moq-dev/moq/issues/13160)

## Related

- [Carry horizontal video flip across moq-mux containers](/quest/0.22.x/mux-container-flip.md) - follow-up carrying `video.flip` across containers, `Muxer`, and `mp4::Reader`
