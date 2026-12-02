# [M] Extract CEA-608 captions as text tracks

## Goal

Define the `cea608` hang text format and have the H.264 and H.265 importers
extract A/53 `GA94` CEA-608 `cc_data` from video SEI into per-channel
`role: "caption"` catalog text tracks (`CC1` to `CC4`) in presentation order,
while leaving the video bitstream's SEI untouched so passthrough HLS, DASH, and
MPEG-TS packagers keep in-band captions without re-stitching.

## Plan

Decided 2026-11-23 (maintainer, on
[moq-dev/moq#9443](https://github.com/moq-dev/moq/pull/9443#issuecomment-7091545924)):
✅ extract in-band captions at import into catalog text tracks (rejected:
players parse SEI on decode).
[moq-dev/moq#9442](https://github.com/moq-dev/moq/issues/9442) asks for the
rejected player-side option, an opt-in `DecoderInput.emitSei`; this quest
answers its need, so it closes the issue (decided 2026-11-23, maintainer,
`/quest-import`).

Decided 2026-12-02 (maintainer, `/quest-plan`, revising 2026-11-23's
SEI-stripping and WebVTT-decoding plan after
[moq-dev/moq#10360](https://github.com/moq-dev/moq/pull/10360) and
[moq-dev/moq#10361](https://github.com/moq-dev/moq/pull/10361)):

- ✅ Leave A/53 caption SEI untouched in imported video (rejected: stripping
  SEI from video). Why: ~1.26 kbps overhead
  ([moq-dev/moq#4934](https://github.com/moq-dev/moq/pull/4934)), avoids SEI
  NAL rewriting and emulation-prevention re-escaping, and lets passthrough
  HLS/DASH/TS packagers keep in-band captions with zero stitching.
- ✅ Publish one raw `format: "cea608"` text track per channel (`CC1` to `CC4`)
  carrying 2-byte pairs in presentation order (rejected: decoding 608/708 to
  WebVTT at import, which adds live cue-end latency and flattens
  roll-up/styling; one combined `cc_data` track per broadcast, which forces a
  sub-channel picker in every player).
- ✅ Align caption track groups with the video track's keyframes, opening a
  group only when non-padding pairs arrive (rejected: cutting on 608 state
  resets such as EOC/EDM; synthesizing screen-state snapshots at every group
  start). Why: keeps the importer stateless, emits no empty groups during
  silence, and matches in-band SEI late-join recovery while surviving video ABR
  switches.
- ✅ Plan `cea608` end-to-end first, with `cea708` following in
  [caption-708](/quest/m4/caption-708.md) (rejected: extracting both now while
  rendering only 608; planning both end-to-end upfront).
- ✅ Keep MSF's `accessibility` field out of hang and `@moq/watch`, with no
  hang, `moq-mux`, CLI, or `@moq/watch` API changes for it (MSF itself can keep
  `accessibility` in `moq-msf`/`@moq/msf` if needed).

### Wire format (`cea608`)

Add `"cea608"` to `TextFormat` (`TextFormat::Cea608`, additive on
`#[non_exhaustive]` in `rs/hang/src/catalog/text/format.rs`), update the docs
and schema comments in `js/hang/src/catalog/text.ts`, and specify it in
`drafts/draft-lcurley-moq-hang.md` and `doc/concept/hang.md`:

- Each frame payload holds one or more raw 2-byte CEA-608 pairs (`2 * N` bytes,
  `N >= 1`) belonging to that track's single channel, with odd parity bits
  preserved as transmitted, stamped at the access unit's presentation time.
- Padding pairs (`cc_valid == 0`, or `0x80 0x80` / `0x00 0x00` after masking
  parity) are omitted so silent spans emit no frames.
- Groups align with the video track's keyframes (new group on keyframe once
  non-padding pairs arrive). Because 608 is stateful across frames, a consumer
  replays from group start and resets decoder state on track switch or
  discontinuity.

### Importer extraction (`moq-mux`)

Extract in the codec importers (`rs/moq-mux/src/codec/h264/import.rs`,
`rs/moq-mux/src/codec/h265/import.rs`), which see every container's frames in
both Annex-B and length-prefixed framings and already scan SEI for HDR metadata
(`rs/moq-mux/src/codec/color.rs`).

- Perform a read-only walk over SEI NALs using `rbsp_bytes` and `sei_messages`
  (`rs/moq-mux/src/codec/annexb.rs`), leaving the video payload unmodified.
- Match ITU-T T.35 registered messages (payload type 4) whose ATSC A/53 `GA94`
  user data carries `user_data_type_code == 0x03`, check `process_cc_data_flag`
  (`0x40`), skip the reserved `em_data` byte (pairs start at offset 10, per the
  review notes on [moq-dev/moq#9443](https://github.com/moq-dev/moq/pull/9443)),
  and read `cc_count` triples.
- Frames arrive in decode order, so buffer extracted `cc_data` by each access
  unit's PTS (holding back at most the stream's reorder depth) and flush in PTS
  order, including on cut, discontinuity, and finish.
- Demux Field 1 (`cc_type == 0`: `CC1`/`CC2`) and Field 2 (`cc_type == 1`:
  `CC3`/`CC4`) by tracking the sticky channel bit (`b1 & 0x08`) on control
  codes, dropping padding pairs and ignoring `cc_type` 2/3 (CEA-708 DTVCC,
  covered by [caption-708](/quest/m4/caption-708.md)). Triples with `cc_valid`
  0 are padding and bad parity bytes pass through untouched so real feeds'
  noise is not an error; structurally malformed `cc_data` fails the import like
  any malformed input.
- Wire extracted captions to the container importers (`fmp4`, `ts`, `flv`,
  `import/track.rs`), which own the broadcast and catalog, lazily opening a
  `catalog.text` track (`format: "cea608"`, `role: "caption"`, `label: "CC1"`
  to `"CC4"`) when a channel first carries non-padding data. Populate `lang`
  from the MPEG-TS PMT ATSC Caption Service Descriptor (`0x86`) when present.

Public API: additive `TextFormat::Cea608` variant (`#[non_exhaustive]` in
`rs/hang`) and the new `cea608` text renditions in an import's catalog. Wire:
new `"cea608"` value for `TextConfig.format` in
`drafts/draft-lcurley-moq-hang.md`.

## Closes

- [#9442](https://github.com/moq-dev/moq/issues/9442) - a player wants to draw a feed's in-band A/53 captions

## Related

- [Render cea608 text tracks in @moq/watch](/quest/m3/transcribe/caption-watch.md) - decodes and displays the `cea608` tracks this produces
- [Re-insert captions into exported video](/quest/m3/transcribe/caption-export.md) - injects captions into exported video that lacks in-band SEI
- [Extract and render CEA-708 captions](/quest/m4/caption-708.md) - extends this extractor and format to CEA-708 services
- [fMP4 and TS imports publish BCP-47 languages](/quest/m3/import-lang-iso639.md) - shared ISO 639-2 to BCP-47 language mapping for TS descriptors
