# [XS] Write pasp display aspect in fMP4 and MP4 exports

## Goal

fMP4 and MP4 exports (and shared `fmp4::Muxer` init segments) write a `pasp`
box from the catalog's display aspect and coded size whenever they differ
(covering both synthesized video tracks and CMAF passthrough tracks whose init
omits `pasp`), and ignore `pasp` in the `sample_entry` comparison so a
replacement track with a different display aspect does not end the recording.

Non-goals: changing public `moq-mux` APIs or wire formats; carrying `tkhd.matrix`
video rotation (tracked in
[Carry video rotation across moq-mux containers](/quest/0.22.0/mux-container-rotation.md)).

## Plan

Decided 2026-12-22 (afk, /quest-afk): plan writing `pasp` on fMP4/MP4 video
tracks (synthesized and CMAF passthrough when missing) and excluding `pasp`
from `sample_entry` replacement checks in `0.22.0` (alternatives: fold into
[moq-dev/moq#13095](https://github.com/moq-dev/moq/pull/13095) or
[mux-container-rotation](/quest/0.22.0/mux-container-rotation.md)).

Verified locations (`rs/moq-mux/src/container/fmp4/`):

- Import (`config.rs:120-130`) reads `pasp` into `VideoConfig.display_aspect_width`
  and `display_aspect_height` using `crate::codec::video::reduce_aspect`.
- Export synthesis (`mod.rs:669,697`, called by `export.rs:795` and
  `muxer.rs:400`, with `mp4.rs` reusing `fmp4::Export`'s declared `trak`s)
  builds all 7 video sample-entry codecs (`Avc1`, `Avc3`, `Hvc1`, `Hev1`,
  `Av01`, `Vp08`, `Vp09`) without setting `pasp`.
- CMAF passthrough (`extract_init` in `export.rs:1575`, called by `export.rs:778`
  and `muxer.rs:394`) keeps any `pasp` in the supplied init, but bypasses
  `synthesize_video_trak` and leaves `pasp` absent if the supplied init omits
  it while the catalog specifies a non-square display aspect.
- Replacement comparison (`export.rs:752,850`) compares cloned `Stsd` entries
  via `sample_entry()`, which strips AAC bitrate hints and provisional Opus
  fields but still compares `pasp`.

Steps:

1. **Synthesize `pasp` in `synthesize_video_trak` (`mod.rs:669-775`):**
   - Add a helper computing `Option<mp4_atom::Pasp>` from
     `config.display_aspect_width`, `config.display_aspect_height`, and coded
     `(width, height)` via `crate::codec::video::reduce_aspect`:
     `h_spacing / v_spacing = (display_aspect_width * height) / (display_aspect_height * width)`.
   - Omit `pasp` (`None`) when display aspect is absent, zero/invalid, or
     reduces to square pixels (`h_spacing == v_spacing`).
   - Populate `pasp` on all 7 video codec sample entries (`Avc1`, `Avc3`,
     `Hvc1`, `Hev1`, `Av01`, `Vp08`, `Vp09`). Note that `muxer.rs:400` shares
     `synthesize_video_trak`, so HLS/fMP4 shared init segments pick this up
     automatically.
2. **Fill missing `pasp` on CMAF passthrough in `extract_init` (`export.rs:1575`,
   `muxer.rs:394`):**
   - Mirroring how PR `#13095` normalizes `mdhd.language` inside `extract_init`,
     when a CMAF video track's sample entry has `pasp.is_none()` and the
     catalog's `VideoConfig` declares a non-square display aspect differing
     from the sample entry's coded `(visual.width, visual.height)`, populate
     `pasp` using the same helper (leaving any `pasp` the source init already
     carries untouched).
3. **Exclude `pasp` from `sample_entry` (`export.rs:752,850`):**
   - Clear `pasp = None` across all 7 video codec variants in `sample_entry()`
     (mirroring PR `#13095`'s exclusion of display size in MKV's replacement
     check), so a replacement video track with a different aspect ratio
     continues the recording instead of failing with `Error::TrackChanged`.
4. **Note overlap:** [Carry video rotation across moq-mux containers](/quest/0.22.0/mux-container-rotation.md)
   also touches `rs/moq-mux/src/container/fmp4/mod.rs` and `fmp4/export.rs`
   for `tkhd.matrix`; keep changes scoped to `pasp` synthesis/normalization and
   `sample_entry`.
5. **Verify:** add unit/integration tests covering:
   - fMP4 export and `fmp4::Muxer::init` writing exact reduced `pasp` for a
     non-square aspect (e.g. 720x576 VP9 with 20:11 display aspect -> 16:11
     `pasp`) and omitting `pasp` for square pixels;
   - CMAF passthrough export whose supplied init omits `pasp` receiving `pasp`
     from catalog display aspect while an init that already carries `pasp` keeps
     it;
   - finished MP4 export (`rs/moq-mux/src/container/mp4.rs`) keeping `pasp`
     through finish and round-tripping back via `mp4::Import` into catalog
     display aspect;
   - a replacement video track with a different display aspect continuing an
     fMP4/MP4 recording without `Error::TrackChanged`.
   Run `cargo test -p moq-mux` and `just ci`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: https://github.com/moq-dev/moq/pull/13095 to merge, which updates `fmp4/mod.rs`, `fmp4/export.rs`, `fmp4/muxer.rs`, and `mp4.rs` for export metadata

## Closes

- [#13108](https://github.com/moq-dev/moq/issues/13108)

## Related

- [Carry video rotation across moq-mux containers](/quest/0.22.0/mux-container-rotation.md) - also edits `fmp4/mod.rs` and `fmp4/export.rs` for `tkhd.matrix`
- [moq-dev/moq#13095](https://github.com/moq-dev/moq/pull/13095) - parent metadata export PR that filed `#13108`
