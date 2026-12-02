# [L] Re-insert captions into exported video

## Goal

Exporting to a container whose video carries captions in band (MPEG-TS, FLV,
fMP4 including HLS and DASH segments, and Matroska for raw caption tracks)
writes a broadcast's `role: "caption"` text renditions into H.264 or H.265
video as CEA-608/708 `cc_data` in A/53 SEI for any caption channel or service
not already carried in the exported video bitstream (authored WebVTT/TTML, live
transcripts, or transcoded video that dropped SEI), so a broadcast chain, RTMP
ingest, or TV decoder downstream sees the captions it expects. HLS playlists
and DASH manifests declare those caption channels per output video rendition
(HLS `CLOSED-CAPTIONS` groups referenced only by H.264/H.265 variants carrying
them, and DASH CEA-608 `Accessibility` descriptors scoped to those
representations), whether the channel rides in passthrough video SEI or is
injected on export.

## Plan

Decided 2026-11-23 (maintainer, `/quest-run`): ✅ the exporters write every
text format, CEA-608/708 included where the container carries it (rejected:
WebVTT for transcripts only; narrowed 2026-12-02 below so passthrough SEI is
preserved rather than re-injected). The text-native tracks themselves are
[export](/quest/m3/transcribe/export.md)'s.

Decided 2026-12-02 (maintainer, `/quest-plan`): ✅ because
[caption import](/quest/m3/transcribe/caption-import.md) now leaves A/53
caption SEI untouched in imported video, passthrough exports keep their
original in-band captions without re-injection, and this quest injects SEI only
for caption channels or services missing from the exported video bitstream
(authored captions, live transcripts, or transcoded video that dropped SEI).

### Channel ownership, deduplication, and manifest signalling

- **Deterministic upfront channel ownership (no startup sniffing):** resolve
  channel assignment from the catalog before the first access unit, so a live
  export starting during silence neither stalls waiting to prove a channel
  absent nor collides when an in-band channel resumes:
  - Every `format: "cea608"` rendition in the catalog reserves its own original
    channel (`CC1` to `CC4`, as signalled by its control codes / label) upfront.
    Callers may also reserve uncataloged in-band channels via exporter config
    when exporting an external source not imported by `moq-mux`.
  - Text-native `role: "caption"` renditions (`vtt`, `ttml`, `utf8`,
    `transcript`) are assigned only to the remaining unoccupied channels in
    catalog order (`CC1`, `CC3`, `CC2`, `CC4`; and 708 services `1..=63`), so a
    generated transcript never takes a channel owned by a catalog `cea608`
    track even during initial silence.
- **Per-channel/service preservation and merging:** on each H.264/H.265 access
  unit, inspect existing valid non-padding in-band `cc_data` per channel and
  service, preserve those channels intact, and merge only missing channels into
  the same A/53 `cc_data` payload within the frame rate's `cc_count` budget:
  - For a `format: "cea608"` track (which emits frames only at PTS timestamps
    with non-padding data), passthrough video already carries that exact valid
    non-padding channel at that PTS and is preserved untouched; transcoded
    video whose SEI was dropped lacks that channel at that PTS and receives the
    repacked raw pairs cleanly.
  - For a text-native rendition assigned to an unoccupied channel, its encoded
    pairs merge alongside any preserved in-band channels. If an uncataloged
    in-band channel unexpectedly appears in a source not imported by `moq-mux`
    on a channel assigned to a text-native rendition, preserve the in-band
    channel and suppress conflicting injection for that channel (logging once)
    so the two streams are never spliced together.
- **Preserve raw `cea608` channels and sticky context:** keep each raw
  `format: "cea608"` rendition on its original channel (`CC1` to `CC4`) rather
  than reassigning it in catalog order (or rewrite channel bits and parity if
  remapping is ever requested). When merging two channels that share a field
  (Field 1: `CC1` + `CC2`; Field 2: `CC3` + `CC4`) by PTS, re-emit a
  channel-select control code whenever the active channel on that field
  switches so text pairs never inherit the other channel's sticky context.
- **Per-rendition manifest declarations (passthrough and injected):** derive
  HLS and DASH caption signalling from each output video rendition's resolved
  caption channels (only H.264 and H.265 renditions that carry in-band SEI or
  receive SEI injection):
  - In HLS, emit `EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS` (with `INSTREAM-ID`,
    `LANGUAGE`, `NAME`) and reference that `CLOSED-CAPTIONS` group only from
    the H.264/H.265 `EXT-X-STREAM-INF` variants that carry those channels; emit
    `CLOSED-CAPTIONS=NONE` on variants outside the SEI path (such as AV1 or
    VP9).
  - In DASH, scope `Accessibility` (`urn:scte:dash:cc:cea-608:2015`)
    descriptors to the H.264/H.265 `Representation` (or codec-specific
    `AdaptationSet`) elements that actually carry those channels, never to AV1
    or VP9 representations.

### Cue encoding, pacing, and container call sites

Recommendation: for text-native formats (`vtt`, `ttml`, `utf8`, `transcript`),
encode from the cues [export](/quest/m3/transcribe/export.md) converts each
format to, writing roll-up for a transcript and for `utf8`, whose text arrives
as it is spoken, and pop-on for cue formats; assign the unoccupied channels in
catalog order, carrying the language in the HLS `CLOSED-CAPTIONS` entry and,
for MPEG-TS, a caption service descriptor (`0x86`). Pace the `cc_data` triples
at the frame rate's budget (A/53's `cc_count`), and queue text that exceeds it
rather than drop it, which roll-up absorbs by delaying its words.

Insert an SEI NAL into the access unit at the captions' presentation time,
or, when a cue arrives after that frame went out, into the next frame
written, as live broadcast captions lag the speech; no cue is dropped for
arriving late. A transcript's final lands a pause after its speech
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
before framing each H.264/H.265 access unit across every container export path:

- **Push container exporters:** `rs/moq-mux/src/container/fmp4/export.rs`,
  `rs/moq-mux/src/container/ts/export.rs`,
  `rs/moq-mux/src/container/flv/export.rs`, and
  `rs/moq-mux/src/container/mkv/export.rs`. For Matroska H.264/H.265, apply the
  same per-channel/per-service insertion rule for raw `cea608`/`cea708` tracks
  missing from that channel in the video (even when the video already carries
  other in-band channels), while text-native renditions stay on Matroska's own
  `S_TEXT` tracks via [export](/quest/m3/transcribe/export.md).
- **On-demand HLS and DASH segment muxing:** `rs/moq-hls/src/export/rendition.rs`
  builds CMAF fragments directly through `fmp4::Muxer::fragment`
  (`rs/moq-mux/src/container/fmp4/muxer.rs`), bypassing `fmp4/export.rs`. When
  a segment's H.264/H.265 rendition needs caption injection (missing raw
  channels or text-native caption tracks), fetch the caption groups overlapping
  that segment's time span and invoke the shared SEI inserter on the collected
  frames before calling `muxer.fragment`.

Public API: none beyond the exporters' output. Wire: none.

## Required

- [Extract CEA-608 captions as text tracks](/quest/m3/transcribe/caption-import.md) - the A/53 SEI framing and `cea608` text format this packs from
- [Export text renditions as WebVTT and SRT](/quest/m3/transcribe/export.md) - the cue conversion each text-native format goes through
