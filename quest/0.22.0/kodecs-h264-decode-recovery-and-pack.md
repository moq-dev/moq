# [S] Recover damaged pictures and pack I420 once in kodecs-h264 decoder

## Goal

The `kodecs-h264` decoder backend reports damaged or missing-reference pictures as lost and carries on to the next keyframe (matching `openh264`'s `picture_lost` contract instead of either silently dropping later-slice errors or failing `Consumer::read()` on recoverable frame damage), and packs each decoded I420 frame into one buffer without copying chroma planes twice.

Non-goals: modifying upstream `moq-dev/kodecs` decoder recovery internals (tracked upstream in `moq-dev/kodecs` `m1/kodecs-h264/decoder/recovery.md`), changing public API signatures or wire format, or changing other decode backends.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12823](https://github.com/moq-dev/moq/issues/12823)):
- ✅ Match `openh264`'s `picture_lost` contract (`rs/moq-video/src/decode/backend/openh264.rs:187-226`) for recoverable frame damage across both first-slice and later-slice errors, and pack Y/U/V directly into a single allocation in `kodecs_h264::collect` (rejected: silently ignoring later-slice errors; failing `Consumer::read()` on recoverable frame damage; waiting for upstream `moq-dev/kodecs` decoder recovery before fixing the `moq-video` adapter).

Background: [moq-dev/moq#12637](https://github.com/moq-dev/moq/pull/12637) (not yet in `origin/release`) introduced `rs/moq-video/src/decode/backend/kodecs_h264.rs`. Today:
- `decode()` (`kodecs_h264.rs:68-100`) stops on the first `split_annex_b` or `decoder.unit(tag).finish_with(nal)` error and returns `Err` only when `!accepted_slice && !emitted`. A first-slice or missing-reference error returns `Err` and fails `Consumer::read()` (`rs/moq-video/src/decode/consumer.rs:603`, documented at `:332-333`), while a later-slice error silently discards `refusal` and returns `Ok(())` without logging or tracking loss.
- `collect()` (`kodecs_h264.rs:52-62`) packs each plane into its own `Vec<u8>` via `packed(planes[i])` and extends Y with the U and V vectors, allocating three buffers and copying U and V twice per frame.

Guidance:

1. **Match `openh264`'s `picture_lost` contract (`rs/moq-video/src/decode/backend/kodecs_h264.rs`)**:
   - Inspect the error variants returned by `kodecs_h264::split_annex_b`, `decoder.unit(tag).finish_with(nal)`, and `decoder.flush()` to distinguish recoverable picture/slice/reference damage from fatal configuration or unsupported-stream errors.
   - Track `lost: u64` on `KodecsH264` mirroring `Openh264` (`rs/moq-video/src/decode/backend/openh264.rs:187-235`): on a recoverable picture/slice/reference refusal (whether on the first slice, a missing reference, or a later slice), collect any complete earlier pictures, increment `lost` (logging `tracing::warn!` on `lost == 1` and `tracing::trace!` on subsequent lost pictures), and return `Ok(())` so playback carries on to the next keyframe. When the next decoded picture emits in `collect()`, log `tracing::info!` with `lost` and reset `lost = 0`.
   - Keep `Submitted`'s entry for `tag` whenever the decoder may still hold that picture for reordering or flush (`rs/moq-video/src/decode/backend/kodecs_h264.rs:82-83`, such as a buffered IDR whose slices were accepted before a bad trailing non-slice NAL, which is not a lost picture and must keep its exact timestamp until `flush()`). `Submitted` is already bounded at `REMEMBERED = 64` and cleared by `flush()`. Preserve `kodecs_h264_retains_timestamp_after_a_bad_trailing_nal` (`rs/moq-video/src/decode/conformance.rs:414-422`) and `kodecs_h264_releases_complete_picture_on_incomplete_flush` (`:425-437`).
   - Still return `Err` for fatal/unrecoverable errors (such as unsupported profile/bit-depth/stream configuration or timestamp overflow). Verify that `flush()` clears partial/post-error state cleanly so subsequent keyframes decode.
2. **Single-buffer I420 packing (`rs/moq-video/src/decode/backend/kodecs_h264.rs:50-63`)**:
   - Pack Y, U, and V into one allocation instead of three (reuse `I420::from_planes` at `rs/moq-video/src/frame.rs:1033` when `planes[1].stride == planes[2].stride`, or write rows directly into one `Vec::with_capacity(y_len + u_len + v_len)`).
3. **Tests**:
   - Update `kodecs_h264_recovers_picture_and_timestamp_after_truncated_input` (`rs/moq-video/src/decode/conformance.rs:440-450`) from expecting `Err` on the truncated input to expecting `Ok(())` with zero pictures emitted and clean recovery on the next keyframe.
   - Add unit tests in `rs/moq-video/src/decode/backend/kodecs_h264.rs` (or `rs/moq-video/src/decode/conformance.rs` / consumer tests) covering: (a) a first-slice / missing-reference / damaged access unit returns `Ok(())` with no picture and recovers on the next keyframe; (b) a multi-slice access unit whose later slice fails records picture loss instead of silently dropping the error and recovers on the next keyframe; (c) an unrecoverable/unsupported stream error still returns `Err`; (d) decoded I420 bytes match expected Y/U/V layout for both packed and padded strides.

Public API: none. Wire: none.

## Related

- [Reset transcode decoder on group errors instead of reopening](/quest/0.22.x/transcode-decoder-reset.md) - post-error `flush()` behavior across decode backends
- [#13035](https://github.com/moq-dev/moq/issues/13035) - follow-up to expose `picture_lost` to `moq-transcode` across `openh264`, `vpx`, and `kodecs-h264` (requires a new public `moq-video` API)

## Closes

- [#12823](https://github.com/moq-dev/moq/issues/12823)
