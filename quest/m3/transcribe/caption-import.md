# [M] Extract CEA-608 captions as text tracks

## Goal

Define the `cea608` hang text format and optional typed `TextConfig.channel`
field, and have the container importers (`fmp4`, `ts`, `flv`, `mkv`, with
per-broadcast deduplication for multi-variant HLS import) extract A/53 `GA94`
CEA-608 `cc_data` from H.264 and H.265 video SEI into per-channel
`role: "caption"` catalog text tracks (`CC1` to `CC4`) in presentation order,
while leaving the video bitstream's SEI untouched so passthrough HLS, DASH, and
MPEG-TS packagers keep in-band captions without re-stitching.

## Plan

Decided 2026-11-23 (maintainer, on
[moq-dev/moq#9443](https://github.com/moq-dev/moq/pull/9443#issuecomment-7091545924)):
✅ extract in-band captions at import into catalog text tracks (rejected:
players parse SEI on decode). [moq-dev/moq#9442](https://github.com/moq-dev/moq/issues/9442)
asks for the rejected player-side option and closes once
[watch rendering](/quest/m3/transcribe/caption-watch.md) can draw the extracted
tracks.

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
- ✅ Add an optional typed `channel` field on `TextConfig` (`"CC1"` to `"CC4"`
  for `cea608`, `"SERVICE1"` to `"SERVICE63"` for `cea708`, matching HLS
  `INSTREAM-ID` and DASH SCTE-214-1) so raw 2-byte pairs preserve Field 1 vs
  Field 2 identity even when `label` is a human display name like `"English"`
  and exporters know channel identity during startup silence (rejected:
  carrying 3-byte `cc_data` triples on the wire without a catalog channel
  field; encoding channel inside `format` or overloading `label`).
- ✅ Align caption track groups with the video track's keyframes, opening a
  group only when non-padding pairs arrive (rejected: cutting on 608 state
  resets such as EOC/EDM; synthesizing screen-state snapshots at every group
  start). Why: keeps the importer stateless, emits no empty groups during
  silence, and matches in-band SEI late-join recovery while surviving video ABR
  switches.
- ✅ Plan `cea608` end-to-end first, with `cea708` following in
  [caption-708](/quest/m4/caption-708.md) (rejected: extracting both now while
  rendering only 608; planning both end-to-end upfront).
- ✅ Keep MSF's `accessibility` field out of hang `VideoConfig` and
  `@moq/watch`, with no `VideoConfig`, `moq-mux`, CLI, or `@moq/watch` API
  changes for it (MSF itself can keep `accessibility` in `moq-msf`/`@moq/msf`
  if needed).

### Wire format (`cea608` and `TextConfig.channel`)

Add `"cea608"` to `TextFormat` (`TextFormat::Cea608`, additive on
`#[non_exhaustive]` in `rs/hang/src/catalog/text/format.rs`), add an optional
typed `channel` field to `TextConfig` (`rs/hang/src/catalog/text/mod.rs` and
`js/hang/src/catalog/text.ts`, additive on `#[non_exhaustive]`, omitted when
absent, carrying `"CC1"` to `"CC4"` for `cea608` and `"SERVICE1"` to
`"SERVICE63"` for `cea708`, with unknown values preserved verbatim on
republish), update `js/hang/src/catalog/text.ts` docs, and specify both in
`drafts/draft-lcurley-moq-hang.md` and `doc/concept/hang.md`:

- Each frame payload holds one or more raw 2-byte CEA-608 pairs (`2 * N` bytes,
  `N >= 1`) belonging to that track's single channel (`TextConfig.channel`),
  with odd parity bits preserved as transmitted, stamped at the access unit's
  presentation time.
- Padding pairs (`cc_valid == 0`, raw `0x80 0x80` null with parity, or masked
  `0x00 0x00`) are omitted so silent spans emit no frames.
- Groups align with the video track's keyframes: the group cut happens at the
  keyframe's PTS during the PTS-ordered flush (so open-GOP leading B-frames and
  HEVC CRA/RASL pictures with PTS earlier than the keyframe stay in the
  preceding group), and a new group opens only when non-padding pairs arrive.
- Cold-join semantics: because 608 is stateful across frames and groups do not
  carry synthetic state snapshots, a cold decoder starts at its subscribed
  group's first frame and displays captions once the next complete caption
  sequence establishes fresh state (for example, a pop-on caption whose load
  began before the keyframe cut may be missed until the next full pop-on
  sequence, matching in-band SEI on HLS/DASH). A consumer resets decoder state
  on track switch, group sequence gap, or discontinuity.

### Importer extraction (`moq-mux` and `moq-hls`)

Put the A/53 SEI extractor and 608 channel demuxer in a shared codec helper
(e.g. `rs/moq-mux/src/codec/cea608.rs`) and call it from every container
importer that owns a broadcast and catalog (`fmp4/import.rs` across both sample
and whole-fragment paths, `ts/import.rs`, `flv/import.rs`, and `mkv/import.rs`).
Single-track codec importers (`import/track.rs`, used by `moq-ffi` and raw
codec streams) hold no broadcast handle and stay out of scope so no `moq-mux`
or FFI public API changes.

- **Multi-variant import deduplication:** `rs/moq-hls/src/import.rs` builds one
  `fmp4::Import` per video variant sharing a single broadcast and catalog.
  Scan all eligible imported H.264/H.265 variants for caption discovery (so a
  mixed ladder with an uncaptioned transcode beside a captioned passthrough
  variant never misses captions) and elect one active publisher per discovered
  channel (handing off to another variant carrying that channel if the active
  publisher is evicted), so a multi-variant HLS ladder publishes one track per
  channel rather than duplicates per variant.
- Perform a read-only walk over Annex-B or length-prefixed SEI NALs using
  `rbsp_bytes` and `sei_messages` (`rs/moq-mux/src/codec/annexb.rs`), mirroring
  `rs/moq-mux/src/codec/color.rs` and leaving the video payload unmodified.
- Match ITU-T T.35 registered messages (payload type 4) whose ATSC A/53 `GA94`
  user data carries `user_data_type_code == 0x03`, check `process_cc_data_flag`
  (`0x40`), skip the reserved `em_data` byte (pairs start at offset 10, per the
  review notes on [moq-dev/moq#9443](https://github.com/moq-dev/moq/pull/9443)),
  and read `cc_count` triples.
- Frames arrive in decode order, so buffer extracted `cc_data` by each access
  unit's PTS (holding back at most the stream's reorder depth) and flush in PTS
  order, cutting groups at keyframe PTS boundaries and flushing cleanly on cut,
  discontinuity, and finish.
- Demux Field 1 (`cc_type == 0`: `CC1`/`CC2`) and Field 2 (`cc_type == 1`:
  `CC3`/`CC4`) accurately before opening or writing any caption track:
  - On Field 2, track and drop XDS metadata packets (from any XDS start or
    continue code `0x01` to `0x0E` through the `0x0F` end code, handling
    interleaved caption control codes per CEA-608) so program metadata never
    opens or leaks into `CC3`/`CC4`.
  - Drop Text-mode (`T1` to `T4`, entered by `RTD`/`TR`) pairs until a
    caption-mode command strictly limited to `RCL`, `RU2`, `RU3`, `RU4`, or
    `RDC` re-enters caption mode (`EDM`, `ENM`, `PAC`, and `EOC` are valid in
    or do not exit Text mode and must not re-enter caption mode).
  - Drop pairs that arrive before the first caption-mode channel-select control
    code on that field, and update the active sticky data-channel bit
    (`b1 & 0x08`) on **every** CEA-608 control-code pair (`b1 & 0x7f` in
    `0x10..=0x1F`: PACs, mid-row codes, special/extended characters, and
    miscellaneous control codes) to route pairs to `CC1`/`CC2` or `CC3`/`CC4`.
  - Ignore `cc_type` 2 and 3 (CEA-708 DTVCC, covered by
    [caption-708](/quest/m4/caption-708.md)). Triples with `cc_valid == 0` are
    padding, and bad parity bytes pass through untouched so real feeds' noise
    is not an error; structurally malformed `cc_data` fails the import like any
    malformed input.
- Lazily open a `catalog.text` track (`format: "cea608"`, `role: "caption"`,
  `channel: "CC1"` to `"CC4"`, default `label: "CC1"` to `"CC4"`) when a
  channel first carries non-padding caption-mode data.
- **Analog MPEG-TS PMT caption service descriptors (`0x86`):** per ATSC A/65
  §6.9.2, analog (`digital_cc == 0`) `0x86` entries give the language bytes no
  defined meaning and receivers are not expected to rely on `line21_field`.
  Treat an analog `0x86` entry solely as a presence signal: leave field and
  `lang` unset until established independently, and open each `CC1` to `CC4`
  track once the caption stream itself identifies the channel. (Digital
  `digital_cc == 1` entries carry valid service numbers and languages, mapped
  to BCP-47 via the mapping shared with
  [import-lang-iso639](/quest/m3/import-lang-iso639.md) in
  [caption-708](/quest/m4/caption-708.md).)
- **MSF catalog round-trip:** `TextConfig.channel` is a hang catalog field; if
  a raw `cea608` track arrives without `channel` (for example through an MSF
  catalog conversion in `rs/moq-mux/src/catalog/msf/consumer.rs`), players can
  still decode and display its bytes via `@moq/watch`, while exporters that
  require a known channel/field skip in-band SEI packing and `INSTREAM-ID`
  signalling for an unaddressed raw track rather than guessing Field 1 vs
  Field 2.

Public API: additive `TextFormat::Cea608` variant and optional
`TextConfig.channel` field (`#[non_exhaustive]` in `rs/hang`, optional schema
field in `js/hang`), plus the new `cea608` text renditions in an import's
catalog. No `VideoConfig`, `moq-mux`, CLI, or FFI API changes. Wire: new
`"cea608"` value for `TextConfig.format` and optional `TextConfig.channel`
field in `drafts/draft-lcurley-moq-hang.md`.

## Related

- [Render cea608 text tracks in @moq/watch](/quest/m3/transcribe/caption-watch.md) - decodes and displays the `cea608` tracks this produces (and closes #9442)
- [Re-insert captions into exported video](/quest/m3/transcribe/caption-export.md) - injects captions into exported video that lacks in-band SEI and emits manifest declarations
- [Extract and render CEA-708 captions](/quest/m4/caption-708.md) - extends this extractor and format to CEA-708 services
- [fMP4 and TS imports publish BCP-47 languages](/quest/m3/import-lang-iso639.md) - shared ISO 639-2 to BCP-47 language mapping for TS descriptors
