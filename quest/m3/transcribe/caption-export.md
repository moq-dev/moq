# [L] Re-insert captions into exported video

## Goal

Push container exporters whose video carries captions in band (MPEG-TS, FLV,
fMP4, and Matroska for raw caption tracks) write a broadcast's
`role: "caption"` text renditions into H.264 or H.265 video as CEA-608/708
`cc_data` in A/53 SEI for any caption channel or service not already carried in
the exported video bitstream (authored WebVTT/TTML, live transcripts, or
transcoded video that dropped SEI), so a broadcast chain, RTMP ingest, or TV
decoder downstream sees the captions it expects. On-demand HLS and DASH export
(`moq-hls`) keeps passthrough in-band SEI untouched, declares those passthrough
channels per output video rendition in HLS playlists and DASH manifests, and
serves text-native captions as WebVTT sidecars through
[export](/quest/m3/transcribe/export.md) instead of re-injecting stateful SEI
into stateless segments.

## Plan

Decided 2026-11-23 (maintainer, `/quest-run`): ✅ the exporters write every
text format, CEA-608/708 included where the container carries it (rejected:
WebVTT for transcripts only; narrowed 2026-12-02 below so passthrough SEI is
preserved and on-demand `moq-hls` uses passthrough declarations plus WebVTT
sidecars). The text-native tracks themselves are
[export](/quest/m3/transcribe/export.md)'s.

Decided 2026-12-02 (maintainer, `/quest-plan`):

- ✅ Because [caption import](/quest/m3/transcribe/caption-import.md) leaves
  A/53 caption SEI untouched in imported video, passthrough exports keep their
  original in-band captions without re-injection, and SEI insertion runs only
  for caption channels or services missing from the exported video bitstream
  (authored captions, live transcripts, or transcoded video that dropped SEI).
- ✅ Scope SEI re-injection to push container exporters (`ts`, `flv`, `fmp4`,
  and `mkv` for raw caption tracks) and keep on-demand `moq-hls` stateless:
  `moq-hls` declares passthrough in-band SEI channels in HLS/DASH manifests and
  uses [export](/quest/m3/transcribe/export.md)'s WebVTT sidecar subtitles for
  authored and transcribed text-native tracks across all variants (rejected:
  injecting stateful 608 SEI inside stateless on-demand `moq-hls` segments).
  Explicit scope boundary: because [export](/quest/m3/transcribe/export.md)
  stays text-native and `moq-hls` does not inject SEI, imported raw
  `cea608`/`cea708` captions are carried in `moq-hls` only on passthrough
  H.264/H.265 variants (non-passthrough transcoded, AV1, or VP9 variants carry
  only WebVTT sidecars until a future 608-to-WebVTT sidecar decoder is added).
- ✅ Read raw channel/service identity from the typed `TextConfig.channel`
  field (`"CC1"` to `"CC4"`, `"SERVICE1"` to `"SERVICE63"`) added by
  [caption import](/quest/m3/transcribe/caption-import.md), keeping `label`
  strictly for display.
- ✅ Match passthrough H.264/H.265 video renditions to catalog `cea608` tracks
  by `video.broadcast == text.broadcast` (rejected: adding a source video track
  reference field on `TextConfig`, accepting the rare multi-H.264-track ingest
  limitation such as Enhanced RTMP with two H.264 tracks where only one carries
  captions).

### Channel ownership, field bandwidth, and deduplication (push exporters)

- **Upfront channel reservation and safe passthrough defaults:**
  - Every `format: "cea608"` rendition in the catalog reserves its own typed
    `TextConfig.channel` (`CC1` to `CC4`) and its corresponding Line 21 field
    (Field 1 for `CC1`/`CC2`; Field 2 for `CC3`/`CC4`) upfront, even during
    startup silence before any frames arrive. Likewise, every
    `format: "cea708"` rendition reserves its typed `TextConfig.channel`
    (`SERVICE1` to `SERVICE63`) upfront.
  - **Passthrough safety for lazily opened 608 and unextracted 708:** because
    containers without digital PMT declarations (fMP4, FLV, MKV, and TS with
    analog or absent `0x86`, where analog `0x86` is only a presence signal
    leaving field ownership unknown) open `cea608` tracks lazily on first data,
    and `m3` has no `cea708` extractor yet
    ([caption-708](/quest/m4/caption-708.md) lives in `m4`):
    - On passthrough H.264/H.265 video whose in-band 608 field ownership is
      unknown (including feeds with an analog `0x86` presence signal), keep
      fields with unknown ownership out of upfront transcript allocation
      (reserving Field 1 `CC1` by default, and starting text-native 608
      assignment on Field 2 `CC3` only when Field 2 is known free or not
      declared occupied).
    - Never drop or overwrite existing valid non-padding in-band source
      captions. If an undeclared in-band 608 channel appears on a field already
      used by an injected text-native rendition, stop all synthetic writes to
      that channel immediately as soon as the source claims it (never queueing
      a delayed `EDM` clear onto the source-owned channel where it could erase
      the source's own caption; emit a clear only on a separate injected
      channel still safe to address, log once, and keep any 708 copy where
      supported).
    - For CEA-708 in `m3` (before `caption-708` establishes per-service DTVCC
      ownership), restrict 708 injection to video known to be free of source
      DTVCC (such as a transcode that stripped caption SEI), preserving
      passthrough video's in-band DTVCC (`cc_type` 2 and 3) untouched so a
      silent passthrough feed that later emits Service 1 never collides with an
      injected transcript on Service 1.
- **Per-field CEA-608 cadence (distinct from DTVCC `cc_count`):**
  - Derive the available per-field CEA-608 slots per output picture from the
    output frame rate and picture structure per SMPTE ST 334-2 Table 3
    (matching FFmpeg's `ccfifo` pacing, including 23.976 fps 3:2 pulldown
    pictures that carry three 608 pairs with two on one field), NOT the larger
    DTVCC `cc_count` budget.
  - Fill only unused or padding slots (`cc_valid == 0` or `0x80 0x80`) of the
    matching field within that picture's cadence budget, queuing overflow pairs
    for later frames. When both Field 1 and Field 2 are already occupied on a
    passthrough feed (for example, `CC1` on Field 1 and `CC3` on Field 2), omit
    the 608 copy for an additional text-native rendition rather than growing an
    unbounded queue on a full field, keeping the 708 copy where supported.
- **Original-PTS deduplication for raw tracks:** on each H.264/H.265 access
  unit, inspect existing valid non-padding in-band `cc_data` per channel and
  service, preserve existing in-band channels intact, and merge missing
  channels within per-field 608 and DTVCC `cc_count` limits:
  - For a raw `format: "cea608"` (or `cea708`) track, deduplicate against the
    video's in-band `cc_data` at the pair's **original PTS** first (keeping a
    bounded record of which channels each recently emitted video AU already
    carried in band, and discarding any raw pair whose original-PTS video AU
    already carried valid non-padding data for that channel). If a raw pair
    still needs insertion and the output video has no access unit at that exact
    original PTS (for example, a 60 fps source transcoded to 30 fps with SEI
    dropped), schedule it onto the first eligible output access unit in order
    within the field's 608 budget.
  - Keep each raw `format: "cea608"` rendition on its original
    `TextConfig.channel` (`CC1` to `CC4`) rather than reassigning it in catalog
    order (or rewrite channel bits and parity if remapping is ever requested).
    When merging two channels that share a field (Field 1: `CC1` + `CC2`;
    Field 2: `CC3` + `CC4`), re-emit a channel-select control code whenever the
    active channel on that field switches so text pairs never inherit the other
    channel's sticky context.

### Cue encoding, pacing, and push container call sites

Recommendation: for text-native formats (`vtt`, `ttml`, `utf8`, `transcript`),
encode from the cues [export](/quest/m3/transcribe/export.md) converts each
format to, writing roll-up for a transcript and for `utf8`, whose text arrives
as it is spoken, and pop-on for cue formats; assign unoccupied 608 fields and
708 services per the rules above, carrying the language in MPEG-TS's caption
service descriptor (`0x86`). Pace DTVCC triples at the frame rate's `cc_count`
budget and 608 pairs at the per-field 608 rate, queuing text that exceeds the
budget rather than dropping it, which roll-up absorbs by delaying its words.

For text-native cues, insert an SEI NAL into the access unit at the captions'
presentation time, or, when a cue arrives after that frame went out, into the
next frame written, as live broadcast captions lag the speech; no cue is
dropped for arriving late. A transcript's final lands a pause after its speech
([crate](/quest/m3/transcribe/crate.md)), so a container sink's existing
release delay (`--delay`) is the caption budget: a cue inside it lands on
time, and an export that wants every caption aligned raises it past the
transcript's lag. A cue that missed its frame starts from the next one,
ahead of later cues, so lateness shifts captions but never reorders them.
At the end of the video, the sink already holds its last frames for the
release delay, so it keeps them until each caption rendition's open group
finishes or that delay runs out, then writes pending finals and queued text
over those frames at the pacing budget. Text that no remaining frame can
carry, and a cue arriving after the last frame went out, has no access unit
to ride and is lost, as when a broadcast chain cuts mid-caption. The exporter
reports the lost cues in its result rather than ending as if every caption
was written.

This quest adds the SEI NAL writer (with emulation-prevention escaping) in
`rs/moq-mux/src/codec/annexb.rs` and the A/53 `GA94` `cc_data` packer in the
codec layer (since [caption import](/quest/m3/transcribe/caption-import.md) is
read-only), and invokes it before framing each H.264/H.265 access unit in the
push container exporters: `rs/moq-mux/src/container/fmp4/export.rs`,
`rs/moq-mux/src/container/ts/export.rs`,
`rs/moq-mux/src/container/flv/export.rs`, and
`rs/moq-mux/src/container/mkv/export.rs`. For Matroska H.264/H.265, apply the
same per-channel/per-service insertion rule for raw `cea608`/`cea708` tracks
missing from that channel in the video (even when the video already carries
other in-band channels), while text-native renditions stay on Matroska's own
`S_TEXT` tracks via [export](/quest/m3/transcribe/export.md).

### On-demand HLS and DASH manifest declarations (`moq-hls` and `moq-transcode`)

`moq-hls` does not inject SEI into on-demand segments (`fmp4::Muxer::fragment`):
passthrough H.264/H.265 renditions keep their original in-band SEI intact, and
authored/transcribed text-native captions are served as WebVTT sidecars through
[export](/quest/m3/transcribe/export.md).

- **Forward source text tracks in `moq-transcode`:** update
  `rs/moq-transcode/src/catalog.rs` to forward source `text` rendition
  references (`config.broadcast = Some(rel)`) alongside `video` and `audio` so
  derivative catalogs preserve source caption tracks and passthrough
  declarations work on transcoded ladders.
- **Per-rendition passthrough matching:** match H.264 and H.265 renditions to
  catalog `cea608` tracks via `video.broadcast == text.broadcast` (matching
  both direct imports where both are `None` and derivative catalogs where
  source video and captions reference the source broadcast while transcoded
  rungs live locally with `broadcast: None`). Never advertise in-band captions
  on AV1, VP9, or transcoded renditions that dropped SEI.
- **HLS (RFC 8216 §4.3.4.1 and §4.3.4.2):** emit
  `EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS` using `INSTREAM-ID` from
  `TextConfig.channel` (skipping any raw track lacking `channel`), `LANGUAGE`
  from `TextConfig.lang`, and `NAME` from `TextConfig.label` (falling back to
  `TextConfig.channel` when `label` is absent, and disambiguating duplicate
  names within each group by appending the channel ID so every entry has a
  unique required `NAME`). Reference that `CLOSED-CAPTIONS` group only on the
  matching passthrough H.264/H.265 `EXT-X-STREAM-INF` variants. In a mixed
  playlist containing uncaptioned variants (such as AV1, VP9, or transcoded
  rungs), **omit** `CLOSED-CAPTIONS` on those uncaptioned variants (never mix a
  group reference with `CLOSED-CAPTIONS=NONE`). Also **omit**
  `CLOSED-CAPTIONS=NONE` when an H.264/H.265 source may discover undeclared
  channels after a silent intro (documenting that late-discovered channels
  require a master playlist reload); emit `CLOSED-CAPTIONS=NONE` only when no
  variant in the playlist can carry closed captions (e.g. AV1/VP9-only).
- **DASH (MPEG-DASH MPD schema):** place `Accessibility`
  (`urn:scte:dash:cc:cea-608:2015`, built from `TextConfig.channel` and `lang`)
  on `AdaptationSet` (never directly under `Representation`). Keep same-codec
  representations in one `AdaptationSet` only when every representation in that
  set shares the same caption channel set; whenever a same-codec ladder mixes
  captioned passthrough representations and uncaptioned transcoded
  representations, split them into separate `AdaptationSet`s by caption
  availability (so passthrough captions stay declared) and link the split sets
  with `urn:mpeg:dash:adaptation-set-switching:2016` `SupplementalProperty` so
  ABR switching keeps working. Omit caption `Accessibility` on AV1/VP9 sets.

Public API: none beyond the exporters' output. Wire: none.

## Required

- [Extract CEA-608 captions as text tracks](/quest/m3/transcribe/caption-import.md) - defines `format: "cea608"`, `TextConfig.channel`, and the read-only A/53 parser
- [Export text renditions as WebVTT and SRT](/quest/m3/transcribe/export.md) - the cue conversion each text-native format goes through
