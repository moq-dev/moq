# [S] Write TTML renditions as IMSC1 stpp in fMP4

## Goal

The fMP4 and MP4 exporters write a `ttml` text rendition as an IMSC1 (`stpp`)
track carrying each TTML document, so its styling survives the export.
Once [text export](/quest/0.23.x/text-export/fmp4.md) re-lands, they leave `ttml`
out while Matroska, HLS, and the `moq export vtt` and `moq export subrip`
sidecars convert it to WebVTT or SubRip cues.

## Plan

Decided 2026-12-06 (maintainer, PR
[moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828#issuecomment-7468790647)):
✅ land WebVTT/SRT text export without TTML in fMP4 and leave this quest to
the `stpp` step (rejected: writing `ttml` as `wvtt` in fMP4 meanwhile, which
loses its styling; holding that PR until mp4-atom ships `stpp`).

mp4-atom 0.17.1 has no `stpp` sample entry, and the MP4 recorder
(`rs/moq-mux/src/container/mp4.rs`) re-encodes the `moov` through mp4-atom, so
patching the bytes after encoding (as the `rs/moq-hls/src/import.rs` tests do)
does not reach the recorded file. Once mp4-atom releases an `Stpp` codec:

- Bump `mp4-atom` in the workspace `Cargo.toml`.
- Write an `stpp` `trak` for `ttml` beside `wvtt::trak` in
  `rs/moq-mux/src/container/fmp4/`, with the TTML namespace, and accept `ttml`
  where `wvtt::supports` gates text tracks (both return with
  [text export](/quest/0.23.x/text-export/fmp4.md)). Each catalog frame is one
  sample carrying the TTML document, retimed only as ISO/IEC 14496-30
  requires (the inverse of the `ttml::rewrite` that `fmp4::Import` applies
  when it reads `stpp`).
- Read `stpp` through mp4-atom's codec in `rs/moq-mux/src/container/fmp4/import.rs`
  instead of `Codec::Unknown`, and drop the byte patch in the `moq-hls` tests.
- Verify a second way: MP4Box reads the recorded MP4's `stpp` track and
  exports the TTML documents.

Public API: `ttml` renditions in the fMP4/MP4 output. Wire: none.

## Waiting

- kixelated/mp4-atom: an `Stpp` sample entry codec in a released version
  ([kixelated/mp4-atom#282](https://github.com/kixelated/mp4-atom/issues/282));
  check the issue and the crate's releases on crates.io.

## Required

- [Re-land WebVTT and SubRip text export](/quest/0.23.x/text-export/fmp4.md) - the `wvtt` writer and text path in the fMP4 exporter this extends
