# [M] fMP4 import keeps every AV1 group decodable when the source sends its sequence header once

## Goal

Every independently joinable AV1 group that `moq-mux`'s fMP4 import
publishes starts with a sequence header whenever the source supplied one,
either in `av1C`'s `configOBUs` or earlier in the same coded sequence. A late
joiner, such as a subscriber or `moq transcode` joining live, then decodes
pictures from its first group. Keyframes that already carry a sequence header
and temporal delimiters pass through untouched, and no keyframe gets a second
copy.

Not here:

- CMAF passthrough output, whose init segment keeps `av1C` for the decoder.
- A `moq-video` decoder prefix taken from `av1C` (the issue's other option):
  restoring headers at import fixes every subscriber, not one decoder.
- A warning for a decoder that gets keyframes but never produces a picture.
- MKV and FLV AV1 import, which also configure from `av1C` (MKV keeps it as
  the catalog `description`). The issue's source is fMP4. Once the shared
  rule below exists, applying it there is a small follow-up if a source shows
  the same failure.

## Plan

Imported 2026-12-17 from [#12146](https://github.com/moq-dev/moq/issues/12146),
an external report: an fMP4 AV1 source whose header appears only in `av1C`
and the first keyframe (NVIDIA's encoders do this by default) transcodes to
0 frames per rung with no warning.

- **Cause**: `rs/moq-mux/src/container/fmp4/config.rs` (`Codec::Av01`) builds
  the catalog entry from `av1C` and keeps neither its `configOBUs` sequence
  header nor anything for the writer. Groups after the first then publish
  without a header.
- **Reuse the helpers, not the policy**: the raw AV1 importer
  (`rs/moq-mux/src/codec/av1/import.rs`) restores a header only to the
  keyframe after one it dropped (`owed_seq`, set in `dropped()`), so its
  policy would leave fMP4's later groups bare. Share only its
  `find_sequence_header` and `with_sequence_header` (which writes after a
  leading temporal delimiter), and give the fMP4 path its own rule: every
  sync sample without a sequence header gets the held one.
- **Track the header**: seed it from `av1C`'s `configOBUs`, and replace it on
  each in-band sequence header, since a new one starts a new coded sequence.
- **Streamed framing**: `write_mdat` in
  `rs/moq-mux/src/container/fmp4/import.rs` calls `open_sample`, which opens
  each frame with its declared length (`producer.open(frame, sample.range.len())`)
  before its bytes arrive. For an AV1 sync sample, scan its OBU headers before
  opening (each a header, optional extension byte and LEB128 size, skipping
  the payloads) up to the first frame or frame-header OBU, bounded by the
  sample's declared range. A sequence header after a temporal delimiter,
  metadata or padding counts. If none comes first and one is held, open with
  its length added and write it first, after any temporal delimiter.
- **Tests** in `rs/moq-mux/src/container/fmp4/import_test.rs`:
  - An `av1C` holding the header with samples carrying it only on the first
    keyframe publishes every group with exactly one leading header. So does
    an `av1C` without it whose first keyframe carries it.
  - A stream with the header on every keyframe imports byte-identically to
    today.
  - A sample split across reads lands the same as a whole one.
- **Real surface**: rerun the issue's pipeline, `moq import fmp4` of such a
  clip, then `moq transcode` with a software decoder, and see frames on every
  rung.

Decided 2026-12-17 (afk, /quest-afk): fix at import by reusing
`codec/av1/import.rs`'s insertion (rejected: a decoder keyframe prefix in
`moq-video`, which leaves other subscribers broken).

Public API: none. Wire: none. Groups gain the in-band header that `moq-mux`'s
AV1 model (`rs/moq-mux/src/codec/av1/mod.rs`) already expects.

## Closes

- [#12146](https://github.com/moq-dev/moq/issues/12146)
