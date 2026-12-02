# [L] Extract and render CEA-708 captions

## Goal

Define `format: "cea708"` in hang, extract per-service DTVCC service blocks
from H.264 and H.265 A/53 SEI in `moq-mux`'s container importers into separate
`role: "caption"` catalog text tracks (`Service 1` to `Service 63`, leaving
video SEI untouched and aligning groups with video keyframes), decode and
render `cea708` tracks in `@moq/watch` through its normal `text` track path,
and repacketize raw `cea708` tracks back into DTVCC SEI when exporting video
that lacks in-band 708 SEI.

## Plan

Decided 2026-12-02 (maintainer, `/quest-plan`):

- ✅ Follow-up after `cea608` ships end-to-end (rejected: extracting `cea708`
  without rendering it, or blocking `cea608` on a full 708 window/style
  renderer in `@moq/watch`).
- ✅ One `format: "cea708"` text track per service carrying raw DTVCC
  service-block bytes in PTS order, with video SEI left untouched and groups
  aligned with video keyframes (rejected: flattening 708 to WebVTT at import;
  one combined `cc_data` track; player-side SEI parsing).

Implementation guidance:

- **Wire format:** add `TextFormat::Cea708` (`#[non_exhaustive]` in
  `rs/hang/src/catalog/text/format.rs`), update `js/hang/src/catalog/text.ts`
  docs, and specify `"cea708"` in `drafts/draft-lcurley-moq-hang.md` and
  `doc/concept/hang.md`. Each frame carries raw DTVCC service-block bytes for
  one service at the access unit's PTS; groups cut at the video keyframe's PTS
  during the PTS-ordered flush and open only when service data arrives. Cold
  joins start at the subscribed group's first frame and display once the next
  complete window/caption sequence establishes state.
- **Importer (`moq-mux`):** extend
  [caption import](/quest/m3/transcribe/caption-import.md)'s shared A/53 `GA94`
  extractor (invoked by `fmp4`, `ts`, `flv`, and `mkv` importers) to reassemble
  DTVCC packets (`cc_type == 3` start, `cc_type == 2` continuation) and demux
  service blocks by `service_number` (`1..=63`) without implementing a full 708
  renderer in Rust. Open each service lazily as a `catalog.text` track
  (`format: "cea708"`, `role: "caption"`, `label: "Service N"`, with `lang` from
  MPEG-TS PMT ATSC Caption Service Descriptor `0x86` when present).
- **Player (`@moq/watch`):** add `"cea708"` to `RENDERABLE` in
  `js/watch/src/text/source.ts` and implement a pure DTVCC service decoder
  (windows, anchors, pen/window styles, C0/C1/G0/G1/G2/G3 character tables) and
  DOM renderer (`textContent` only) inside `js/watch/src/text/renderer.ts`,
  reading groups sequentially one at a time and resetting decoder state on
  sequence gap, track switch, or discontinuity, covered by an end-to-end
  import-to-watch test.
- **Exporter (`moq-mux` and `moq-hls`):** extend
  [caption export](/quest/m3/transcribe/caption-export.md)'s push container
  SEI insertion (`fmp4/export.rs`, `ts/export.rs`, `flv/export.rs`, and
  `mkv/export.rs`) to reserve every raw `format: "cea708"` track's original
  service number (`1..=63`) before allocating 708 services to text-native
  captions, repacketize raw `format: "cea708"` service blocks into DTVCC
  `cc_data` (`cc_type` 3/2) per missing service (using original-PTS
  deduplication, with ordered placement on the first eligible output AU when
  frame-rate conversion drops the original PTS) when the exported video lacks
  those services in band, and extend `moq-hls` passthrough declarations with
  HLS `CLOSED-CAPTIONS` (`SERVICE1`..`SERVICE63`, omitting the attribute on
  uncaptioned variants in mixed playlists per RFC 8216 §4.3.4.2) and DASH
  `urn:scte:dash:cc:cea-708:2015` `Accessibility` elements on `AdaptationSet`s
  for passthrough H.264/H.265 renditions carrying those services.

Public API: additive `TextFormat::Cea708` (`#[non_exhaustive]` in `rs/hang`).
Wire: new `"cea708"` value for `TextConfig.format` in
`drafts/draft-lcurley-moq-hang.md`.

## Required

- [Extract CEA-608 captions as text tracks](/quest/m3/transcribe/caption-import.md) - shared A/53 SEI extractor, PTS reorder buffer, and caption track wiring in `moq-mux`
- [Render cea608 text tracks in @moq/watch](/quest/m3/transcribe/caption-watch.md) - sequential binary caption track rendering path inside `Text.Renderer`
- [Re-insert captions into exported video](/quest/m3/transcribe/caption-export.md) - container-level SEI writer and manifest signalling this extends for raw `cea708` service blocks
