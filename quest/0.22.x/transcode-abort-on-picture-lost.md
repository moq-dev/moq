# [S] Abort transcoded groups on video decode picture loss

## Goal

Expose a lost-picture signal from `moq-video` across all decoder backends (`openh264`, `vpx`, `videotoolbox`, and `kodecs-h264`), and abort the transcoded group on every rung in `moq-transcode` whenever a source group loses any picture during decoding so partial groups are never finished as whole.

## Plan

Decided 2026-12-22 (afk, /quest-afk): ✅ Expose an additive cumulative `lost()` counter on `moq_video::decode::Decoder` and `Sink` rather than a breaking decode outcome enum so `0.22` stays non-breaking, and abort the transcoded group in `moq-transcode` whenever `lost()` advances during a source group (rejected: breaking decode return enum in `0.23`; closing and accepting short gaps).

Background: `moq-video` decode backends that follow the `picture_lost` recovery contract (`openh264` at `rs/moq-video/src/decode/backend/openh264.rs:196,349`, `vpx` at `rs/moq-video/src/decode/backend/vpx.rs:135,236-259`, `videotoolbox` at `rs/moq-video/src/decode/backend/videotoolbox.rs:425-469`, and `kodecs-h264` once [moq-dev/moq#12823](https://github.com/moq-dev/moq/issues/12823), planned in [moq-dev/moq#13025](https://github.com/moq-dev/moq/pull/13025), lands) log picture loss and return `Ok(())` with no emitted frame so `moq_video::decode::Consumer::read()` can recover at the next keyframe. Because `moq-transcode` only maps `Err` to `Item::Lost`, a damaged mid-group frame causes `decode_group` (`rs/moq-transcode/src/feed.rs:514-561`) to return `Ok(true)`, `feed.rs:444` to emit `Item::End(group.end())`, and `rung.rs:1060-1065` (as well as one-shot `fetch` at `rs/moq-transcode/src/rung.rs:1080-1155`) to finish a partial group with a full `GROUP_END` span that relays cache and serve as whole.

Guidance:

1. **Cumulative `lost()` counter on `moq_video::decode::backend::Backend`** (`rs/moq-video/src/decode/backend/mod.rs:172-235`):
   - Add `fn lost(&self) -> u64 { 0 }` to `Backend`, returning a monotonic cumulative count of pictures dropped by the backend (never reset on recovery or `flush()`).
   - `openh264` (`rs/moq-video/src/decode/backend/openh264.rs:111,196-237,349,369`): keep the per-run `lost` counter for `"picture recovered"` logging, and maintain a separate cumulative `total_lost: u64` incremented in `picture_lost` that is never cleared in `picture_out()` or `flush()`.
   - `vpx` (`rs/moq-video/src/decode/backend/vpx.rs:45-48,135-151,236-265`): add a cumulative `total_lost: u64` incremented in `picture_lost` that is never cleared when `Chain::Broken` recovers to `Chain::Intact` or on `flush()`.
   - `videotoolbox` (`rs/moq-video/src/decode/backend/videotoolbox.rs:425-485`): add a cumulative `total_lost: u64` incremented whenever an access unit is dropped on `Submitted::Lost` without immediate keyframe recovery, skipped under `Recovery::AwaitKeyframe`, or dropped by VideoToolbox with a null image (`Submitted::Decoded(None)` at `:479`, after confirming no valid non-output access unit reaches `submit`, since parameter-set-only units already return early at `:438`). Do not increment when a keyframe immediately succeeds on the rebuilt session (`:454-462`), and do not count `Recovery::Leading(floor)` skips of open-GOP leading pictures preceding the restart keyframe.
   - `kodecs-h264` (`rs/moq-video/src/decode/backend/kodecs_h264.rs:69-98`): add a cumulative `total_lost: u64` returned by `Backend::lost()`, incremented on refused or partial-slice-dropped pictures (including later-slice refusals that return `Ok(())` today, and full `picture_lost` recovery once [moq-dev/moq#12823](https://github.com/moq-dev/moq/issues/12823) lands).
   - Audit the remaining backends (`nvdec`, `vaapi`, `v4l2`, `mediafoundation`, `mediacodec`) to confirm none drop damaged pictures while returning `Ok(())` without incrementing `lost()`. Do not count pre-first-keyframe delta gating in `Decoder::decode` (`rs/moq-video/src/decode/decoder.rs:289-293`) as lost (normal mid-GOP join for `Consumer`).
   - **Open-GOP leading pictures**: shipped code supports open-GOP H.264 streams (`rs/moq-mux/src/codec/h264/split.rs:262-263`, `rs/moq-mux/src/container/producer.rs:868,1040-1077`, `test/ts/open-gop.py:6-10`), while `moq-transcode` flushes the decoder at every group boundary (`feed.rs:168,556`; `Openh264::flush()` replaces the decoder at `openh264.rs:366-375`) and opens a fresh decoder per fetched group (`rung.rs:1096`). Confirm what each backend returns for leading pictures (`frame.timestamp < keyframe_timestamp`) after a flush/fresh open, and exclude those leading pictures from aborting the group in `moq-transcode` (skip submitting leading pictures whose prior-GOP references were wiped at the group boundary, mirroring `moq_video::decode::Consumer` at `rs/moq-video/src/decode/consumer.rs:577-583`, or exclude their `lost()` increments from the group-abort check) so open-GOP H.264 groups are not aborted on every boundary.
2. **Additive `Decoder::lost(&self) -> u64` and `Sink::lost(&self) -> u64`**:
   - Add `pub fn lost(&self) -> u64` on `Decoder` (`rs/moq-video/src/decode/decoder.rs:170-378`) delegating to `self.backend.lost()`.
   - Add synchronous `pub fn lost(&self) -> u64` on `Sink` (`rs/moq-video/src/decode/sink.rs:58-100`): carry the updated `decoder.lost()` back in the `oneshot` reply of `Request::Decode` and `Request::Flush` and store `lost: u64` on `threaded::Inner` so callers read it synchronously without shared mutable atomics.
   - Give each export one plain doc line noting that the count is cumulative and never reset by recovery or `flush()`. `moq-ffi` wraps `decode::Consumer` rather than `Decoder`/`Sink`, so no FFI wrapper update is needed.
3. **Abort partial groups in `moq-transcode` on both live and fetch paths**:
   - **Live feed** (`rs/moq-transcode/src/feed.rs:80-195,443-453,514-561`): add `fn lost_count(_decoder: &Self::Decoder) -> u64 { 0 }` to `Source`, returning `decoder.sink.lost()` on `VideoConfig`. In `decode_group`, snapshot `lost_before` before decoding frames; if `S::lost_count(decoder) > lost_before` after the frame loop, run `S::lost(decoder)` instead of `S::boundary` and return `Ok(false)` (flushing buffered tail while keeping the decoder alive, aligning with `/quest/0.22.x/transcode-decoder-reset.md`). Also recheck `S::lost_count(decoder) > lost_before` after `S::boundary` in case a backend reports loss during `flush()`, returning `Ok(false)` so `feed.rs:445` sends `Item::Lost` and `rung.rs:1067-1071` aborts every rung's output group. Coordinate with open PR [moq-dev/moq#12845](https://github.com/moq-dev/moq/pull/12845) if it lands first.
   - **On-demand fetch** (`rs/moq-transcode/src/rung.rs:1080-1155,1269-1330`): bail out early if `pipeline.decoder.lost() > 0` during the frame loop, and check `pipeline.decoder.lost() > 0` after `pipeline.flush().await?`; call `output.abort()` instead of `output.close(source.end())` whenever any picture was lost.
4. **Tests**:
   - `moq-video`: verify `Decoder::lost()` and `Sink::lost()` stay `0` on clean decode, advance on damaged frames across `openh264`, `vpx`, `kodecs-h264` (and `videotoolbox` on macOS), and do not reset on keyframe recovery or `flush()`.
   - `moq-transcode`: add regression tests on both the live feed -> rung path and the on-demand `fetch` path showing that (a) a group with a damaged mid-group non-leading frame under a `picture_lost` backend (`openh264` or `vpx`) aborts its transcoded output group instead of finishing it as whole while the following clean group still transcodes whole, and (b) an open-GOP H.264 source with leading pictures after a group boundary does not abort its transcoded groups on live or fetch. Verify each test fails before the fix.

Public API: additive `moq_video::decode::Decoder::lost(&self) -> u64` and `moq_video::decode::Sink::lost(&self) -> u64`. Wire: none.

## Closes

- [#13035](https://github.com/moq-dev/moq/issues/13035)

## Related

- [Reset transcode decoder on group errors](/quest/0.22.x/transcode-decoder-reset.md) - touches `rs/moq-transcode/src/feed.rs` group-error handling and post-error `flush()`
