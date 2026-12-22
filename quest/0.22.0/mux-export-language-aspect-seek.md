# [S] Preserve language, MKV display size, and MKV audio seek points in moq-mux

## Goal

fMP4, MP4, and MKV exports write each track's catalog language (mapping BCP-47
back to three-letter ISO 639-2 codes for `mdhd` and Matroska `Language`) or
`und` instead of defaulting to English, MKV import reads track language into
the catalog, MKV export writes video display size when display aspect differs
from coded pixels, and MKV export marks every audio block as a seek point.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of
[moq-dev/moq#12943](https://github.com/moq-dev/moq/issues/12943)): ✅ split
`#12943` into two `S` quests, landing these container metadata and audio
seek-point bug fixes first, followed by
[Carry video rotation across moq-mux containers](/quest/0.22.0/mux-container-rotation.md)
(rejected: combining both into one `M` quest).

- **Language mapping**: add a reverse BCP-47 to three-letter ISO 639-2/T helper
  in `rs/moq-mux/src/container/lang.rs` (currently import-only), falling back
  to `"und"` when absent or unmappable.
- **fMP4 / MP4 export**: pass the track's language (audio catalog `lang`, or
  `"und"` for video and untagged tracks, matching `rs/moq-mux/src/container/mp4.rs:1217`)
  into `build_mdia` (`rs/moq-mux/src/container/fmp4/mod.rs:1076-1081`), which
  currently leaves `mdhd.language` empty (packing to the old Mac code for
  English). Check CMAF passthrough init normalization as well so an empty
  source `mdhd.language` does not leak through as English.
- **MKV export & import language**: write `Language` (and `LanguageIETF` when
  a BCP-47 tag is set, or `"und"` when unset, since Matroska defaults omitted
  `Language` to `"eng"`) on `TrackEntry` in
  `rs/moq-mux/src/container/mkv/export.rs` (`build_video_track_entry` /
  `build_audio_track_entry`). In `rs/moq-mux/src/container/mkv/import.rs`
  (currently discarded at `:2033` in `unused_track_fields_are_discarded_as_they_arrive`),
  read `LanguageIETF` and `Language` on `TrackEntry` with a tight byte bound
  matching MKV's bounded metadata rules and publish audio `lang` (preferring
  `LanguageIETF`, mapping `Language` through `lang::iso639`, leaving `und`
  unset).
- **MKV display size**: in `build_video_track_entry`
  (`rs/moq-mux/src/container/mkv/export.rs:1052-1090`), write `DisplayWidth`
  and `DisplayHeight` (matching `rs/moq-mux/src/container/mkv/import.rs:1326`)
  when `VideoConfig` carries `display_aspect_width` / `display_aspect_height`,
  so non-square pixel aspect ratios (such as 16:11) survive export instead of
  collapsing to 1:1.
- **MKV track-replacement compatibility**: `rs/moq-mux/src/container/mkv/export.rs:610-614`
  currently compares the entire rebuilt `TrackEntry` against the header's
  `TrackEntry` when a rendition moves or a spare replaces a failed track,
  returning `Error::TrackChanged` on any mismatch. Exclude descriptive fields
  (`Language`, `LanguageIETF`, `DisplayWidth`/`DisplayHeight`, and future
  rotation metadata) from that compatibility check (comparing only
  decoder-configuring fields, as `rs/moq-mux/src/container/fmp4/export.rs:715`
  does with sample entries), so swapping to a replacement track with a
  different language or display size does not abort the recording.
- **MKV audio seek points**: in `feed_frame`
  (`rs/moq-mux/src/container/mkv/export.rs:981,1032`), mark every audio
  `SimpleBlock` as a keyframe (`0x80`), matching `:624` which already treats
  all audio frames as sync points rather than passing MoQ's 100 ms group-start
  `frame.keyframe` flag (`moq-dev/moq#9561`).
- Cover language round-trips (`eng`, `spa`, regional BCP-47, and `und`) across
  fMP4, MP4, and MKV, MKV non-square aspect ratio round-trips, MKV
  rendition/spare replacement with differing `lang`, and MKV audio
  `SimpleBlock` keyframe flags with unit/integration tests.

Public API: none. Wire: none.

## Related

- [Carry video rotation across moq-mux containers](/quest/0.22.0/mux-container-rotation.md) - sibling rotation quest that requires this quest and owns closing `#12943`
- [fMP4 imports prefer the elng language](/quest/0.22.x/import-lang-iso639.md) - covers fMP4 `elng` import precedence only
- [moq-dev/moq#12943](https://github.com/moq-dev/moq/issues/12943) - source issue (closed by `mux-container-rotation`)
