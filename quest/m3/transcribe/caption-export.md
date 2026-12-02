# [L] Re-insert captions into exported video

## Goal

Exporting to a container whose video carries captions in band (MPEG-TS, FLV,
fMP4 including HLS and DASH segments, and Matroska for raw caption tracks)
writes a broadcast's `role: "caption"` text renditions into H.264 or H.265
video as CEA-608/708 `cc_data` in A/53 SEI for any caption channel or service
not already carried in the exported video bitstream (authored WebVTT/TTML, live
transcripts, or transcoded video that dropped SEI), so a broadcast chain, RTMP
ingest, or TV decoder downstream sees the captions it expects. HLS playlists
declare every broadcast caption channel with `CLOSED-CAPTIONS`, and DASH
manifests declare them with CEA-608 `Accessibility` descriptors, whether the
channel rides in passthrough video SEI or is injected on export.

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

- **Per-channel/service deduplication (not per-AU):** do not decide
  "skip if this access unit contains GA94" per frame (which skips generated
  transcripts on frames carrying CC1 or padding-only `cc_data`, and splices
  original and injected captions when a source emits SEI only on some frames).
  Instead, inspect valid non-padding in-band `cc_data` per channel/service to
  preserve existing in-band channels/services intact, decide per export and per
  channel/service which channels are already carried by the source video versus
  injected, and merge newly injected channels/services into the same A/53
  `cc_data` payload within the frame rate's `cc_count` budget.
- **Preserve raw `cea608` channels and sticky context:** when injecting a raw
  `format: "cea608"` rendition (for example, into transcoded video whose SEI
  was dropped), preserve its original channel (`CC1` to `CC4`, as signalled by
  its control codes / label) rather than reassigning raw tracks in catalog
  order, or rewrite channel bits and parity if remapping is ever requested.
  Exclude channels already occupied by in-band video SEI or repacked raw
  `cea608` tracks from catalog-order channel assignment for text-native
  renditions (`vtt`, `ttml`, `utf8`, `transcript`). When merging two channels
  that share a field (Field 1: `CC1` + `CC2`; Field 2: `CC3` + `CC4`) by PTS,
  re-emit a channel-select control code whenever the active channel on that
  field switches so text pairs never inherit the other channel's sticky
  context.
- **Manifest declarations for passthrough and injected captions:** emit HLS
  `EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS` (with `INSTREAM-ID`, `LANGUAGE`, `NAME`)
  and DASH `Accessibility` (`urn:scte:dash:cc:cea-608:2015`) for every `cea608`
  channel present in the broadcast's catalog (or injected from text-native
  caption tracks), whether the video carried its SEI in passthrough or had it
  injected on export.

### Cue encoding, pacing, and container call sites

Recommendation: for text-native formats (`vtt`, `ttml`, `utf8`, `transcript`),
encode from the cues [export](/quest/m3/transcribe/export.md) converts each
format to, writing roll-up for a transcript and for `utf8`, whose text arrives
as it is spoken, and pop-on for cue formats; assign the remaining unoccupied
channels in catalog order (`CC1` / 708 service 1, then `CC3` / service 2, and
so on), carrying the language in the HLS `CLOSED-CAPTIONS` entry and, for
MPEG-TS, a caption service descriptor (`0x86`). Pace the `cc_data` triples at
the frame rate's budget (A/53's `cc_count`), and queue text that exceeds it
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
from each container exporter before framing each H.264/H.265 access unit:
`fmp4/export.rs` (which also backs HLS and DASH via `moq-hls`), `ts/export.rs`,
`flv/export.rs`, and `mkv/export.rs` (for raw `cea608`/`cea708` tracks when
exported Matroska video lacks in-band SEI, since
[export](/quest/m3/transcribe/export.md) writes only text-native renditions as
Matroska `S_TEXT` tracks).

Public API: none beyond the exporters' output. Wire: none.

## Required

- [Extract CEA-608 captions as text tracks](/quest/m3/transcribe/caption-import.md) - the A/53 SEI framing and `cea608` text format this packs from
- [Export text renditions as WebVTT and SRT](/quest/m3/transcribe/export.md) - the cue conversion each text-native format goes through
