# [M] H.264 import declares no reordering for a stream that can't reorder

## Goal

`moq-mux`'s Annex-B H.264 import (RTSP, TS, raw H.264) rewrites any SPS
with `pic_order_cnt_type == 2` and no VUI `bitstream_restriction`, adding
`max_num_reorder_frames = 0` and `max_dec_frame_buffering =
max(1, max_num_ref_frames)`. Decoders then output each picture as it
decodes: Chrome's hardware decoder on macOS, VideoToolbox, Safari's HLS,
and gstreamer viewers. The catalog's `reorder` still follows the SPS as the
camera sent it. Concretely: the reporter's camera plays in `<moq-watch>` with no
once-per-GOP stalls. Out of scope: avcC passthrough (fMP4, MKV, the `avc1`
`initialize` path), and SPSs with `pic_order_cnt_type` 0 or 1, since for
those the SPS alone proves nothing.

## Plan

Decided 2026-11-28 (maintainer, `/quest-import` of
[moq-dev/moq#9701](https://github.com/moq-dev/moq/issues/9701)):

- ✅ Rewrite the SPS at ingest in `moq-mux` (rejected: rewriting in the JS
  player before `decode()`, which fixes only Chrome and has nothing in the
  catalog to trigger it). `js/watch` never reads the catalog's `reorder`, so
  declaring it alone would not help. The SPS bytes have to change.
- m3: a named camera user is waiting on it.

What the code does today:

- `sps_reorder` (`rs/moq-mux/src/codec/h264/mod.rs`) returns `None` unless a
  bitstream restriction is present. It never looks at `pic_order_cnt_type`.
- With no VUI at all, `sps_vui` is `None`.
- `Split` caches SPSs and re-inserts them before each keyframe, so
  rewriting there covers the in-band SPS. It also covers the avcC rebuilt
  from the SPS and the `last_sps` comparison.

Guidance:

- Splice rather than re-encode:
  1. Unescape the SPS and drop trailing zero bytes.
  2. Find the stop bit. The bit before it is either `bitstream_restriction_flag`
     or `vui_parameters_present_flag`, and it is 0 in both cases.
  3. Replace it with the new bits. When the VUI is absent, write a minimal
     VUI: the presence flags 0, then the restriction.
  4. Restore the stop bit and byte alignment, and re-apply emulation
     prevention.
- The other restriction fields take the values the spec infers when they
  are absent. Check which edition says 15 or 16 for `log2_max_mv_length_*`.
- Derive the catalog (`Vui::apply`, `sps_reorder`) from the SPS as sent,
  not the rewritten one. A track's declared `reorder` is immutable, and a
  later SPS declaring a larger depth is refused. So publishing the
  synthesized 0 would make a live feed that later switches to a
  B-frame SPS fail the import, or leave paced exports rejecting reordered
  frames. The rewrite is a decoder hint for this SPS only, while catalog
  `reorder` promises a bound for the whole track.
- Leave the SPS as sent when `max(1, max_num_ref_frames)` exceeds the
  level's DPB limit (`codec/video.rs`).
- Share the bit tools rather than add another copy:
  - Move the `unescape` and `escape` helpers from `moq-video`'s openh264
    `output_order.rs` (added in
    [moq-dev/moq#9230](https://github.com/moq-dev/moq/pull/9230)) into
    `moq-mux`'s `codec/annexb.rs`.
  - Merge its `BitWriter` with the one in `codec/aac/mod.rs` into a
    codec-neutral module.
  - Have openh264's relabelling reuse them.
- The output is no longer byte-identical to the camera's SPS. Say so in the
  PR.

Verify two independent ways:

- A property test checks that `h264-reader` re-parses each rewritten SPS
  with every other field unchanged.
- A decode comparison shows bit-identical pictures with and without the
  rewrite.

Then exercise it on a real poc-type-2 stream through moq-rtsp into
`<moq-watch>`.

## Closes

- [#9701](https://github.com/moq-dev/moq/issues/9701) - an H.264 camera whose SPS has no bitstream restriction stutters in Chrome
