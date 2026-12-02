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
  transcripts, authored text tracks, and transcoded/AV1/VP9 renditions
  (rejected: injecting stateful 608 SEI inside on-demand `moq-hls` video
  segments, which couples video segment listing and edge identity to sparse
  caption silence and cross-segment roll-up state).

### Channel ownership and deduplication (push exporters)

- **Deterministic upfront channel ownership (no startup sniffing):** resolve
  channel assignment from the catalog before the first access unit, so a live
  push export starting during silence never stalls waiting to prove a channel
  absent:
  - Every `format: "cea608"` rendition in the catalog (including channels
    opened upfront from source declarations such as MPEG-TS PMT ATSC Caption
    Service Descriptor `0x86` in
    [caption import](/quest/m3/transcribe/caption-import.md)) reserves its own
    original channel (`CC1` to `CC4`, as signalled by its control codes /
    label) upfront. Likewise, every `format: "cea708"` rendition in the catalog
    reserves its own original DTVCC service number (`1..=63`) upfront.
  - Text-native `role: "caption"` renditions (`vtt`, `ttml`, `utf8`,
    `transcript`) are assigned only to the remaining unoccupied 608 channels
    (`CC1`, `CC3`, `CC2`, `CC4`) and unoccupied 708 services (`1..=63`) in
    catalog order, so a generated transcript never takes a channel or service
    owned by a catalog raw caption track even during initial silence.
  - **Undeclared late in-band collision:** if an external source without a
    cataloged `cea608`/`cea708` track or PMT declaration begins emitting
    in-band data mid-stream on a channel already advertised for a text-native
    rendition, keep that advertised channel dedicated to its assigned
    text-native rendition (dropping only the uncataloged colliding channel from
    that AU's `cc_data` and logging once) so two streams never splice or swap
    identity under the advertised language and name.
- **Per-channel/service preservation and original-PTS deduplication:** on each
  H.264/H.265 access unit, inspect existing valid non-padding in-band `cc_data`
  per channel and service, preserve non-colliding in-band channels intact, and
  merge missing channels into the same A/53 `cc_data` payload within the frame
  rate's `cc_count` budget:
  - For a raw `format: "cea608"` (or `cea708`) track, deduplicate against the
    video's in-band `cc_data` at the pair's **original PTS** first (keeping a
    bounded record of which channels each recently emitted video AU already
    carried in band, and discarding any raw pair whose original-PTS video AU
    already carried valid non-padding data for that channel). If a raw pair
    still needs insertion and the output video has no access unit at that exact
    original PTS (for example, a 60 fps source transcoded to 30 fps with SEI
    dropped), schedule it onto the first eligible output access unit in order
    within the `cc_count` budget.
  - For a text-native rendition assigned to an unoccupied channel, its encoded
    pairs merge alongside any preserved in-band channels.
- **Preserve raw `cea608` channels and sticky context:** keep each raw
  `format: "cea608"` rendition on its original channel (`CC1` to `CC4`) rather
  than reassigning it in catalog order (or rewrite channel bits and parity if
  remapping is ever requested). When merging two channels that share a field
  (Field 1: `CC1` + `CC2`; Field 2: `CC3` + `CC4`) by PTS, re-emit a
  channel-select control code whenever the active channel on that field
  switches so text pairs never inherit the other channel's sticky context.

### Cue encoding, pacing, and push container call sites

Recommendation: for text-native formats (`vtt`, `ttml`, `utf8`, `transcript`),
encode from the cues [export](/quest/m3/transcribe/export.md) converts each
format to, writing roll-up for a transcript and for `utf8`, whose text arrives
as it is spoken, and pop-on for cue formats; assign the unoccupied channels in
catalog order, carrying the language in MPEG-TS's caption service descriptor
(`0x86`). Pace the `cc_data` triples at the frame rate's budget (A/53's
`cc_count`), and queue text that exceeds it rather than drop it, which roll-up
absorbs by delaying its words.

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

Keep the SEI NAL writer (with emulation prevention) and A/53 `GA94` packer in
the codec layer (`rs/moq-mux/src/codec/annexb.rs` and the shared A/53 helper
from [caption import](/quest/m3/transcribe/caption-import.md)), and invoke it
before framing each H.264/H.265 access unit in the push container exporters:
`rs/moq-mux/src/container/fmp4/export.rs`,
`rs/moq-mux/src/container/ts/export.rs`,
`rs/moq-mux/src/container/flv/export.rs`, and
`rs/moq-mux/src/container/mkv/export.rs`. For Matroska H.264/H.265, apply the
same per-channel/per-service insertion rule for raw `cea608`/`cea708` tracks
missing from that channel in the video (even when the video already carries
other in-band channels), while text-native renditions stay on Matroska's own
`S_TEXT` tracks via [export](/quest/m3/transcribe/export.md).

### On-demand HLS and DASH manifest declarations (`moq-hls`)

`moq-hls` does not inject SEI into on-demand segments (`fmp4::Muxer::fragment`):
passthrough H.264/H.265 renditions keep their original in-band SEI intact, and
authored/transcribed captions are served as WebVTT sidecars through
[export](/quest/m3/transcribe/export.md). Derive HLS and DASH in-band caption
declarations solely from the H.264 and H.265 renditions that share the same
owning broadcast as the catalog `cea608` track
(`video.broadcast == text.broadcast`, matching both direct imports where both
are `None` and derivative catalogs from `moq-transcode`/`moq-transcribe` where
source video and captions reference the source broadcast while transcoded rungs
live locally with `broadcast: None`), never advertising in-band captions on
AV1, VP9, or transcoded renditions that dropped SEI:

- In HLS (RFC 8216 §4.3.4.2), emit `EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS` (with
  `INSTREAM-ID`, `LANGUAGE`, `NAME`) and reference that `CLOSED-CAPTIONS` group
  only on the H.264/H.265 `EXT-X-STREAM-INF` variants that carry those
  passthrough channels. In a mixed playlist containing uncaptioned variants
  (such as AV1, VP9, or transcoded renditions without SEI), **omit** the
  `CLOSED-CAPTIONS` attribute on those uncaptioned variants (never mix a
  caption group reference with `CLOSED-CAPTIONS=NONE`); emit
  `CLOSED-CAPTIONS=NONE` only when no variant in the playlist carries closed
  captions.
- In DASH (MPEG-DASH MPD schema), place `Accessibility`
  (`urn:scte:dash:cc:cea-608:2015`) elements on `AdaptationSet` (never directly
  under `Representation`), splitting video `AdaptationSet`s whenever same-codec
  representations carry different caption channel sets and omitting caption
  `Accessibility` on AV1, VP9, or uncaptioned transcoded adaptation sets.

Public API: none beyond the exporters' output. Wire: none.

## Required

- [Extract CEA-608 captions as text tracks](/quest/m3/transcribe/caption-import.md) - the A/53 SEI framing and `cea608` text format this packs from
- [Export text renditions as WebVTT and SRT](/quest/m3/transcribe/export.md) - the cue conversion each text-native format goes through
