# [L] Re-insert captions into exported video

## Goal

Exporting to a container whose video carries captions in band (MPEG-TS, FLV,
and fMP4, including HLS and DASH segments) writes a broadcast's
`role: "caption"` text renditions into the H.264 or H.265 video as
CEA-608/708 `cc_data` in A/53 SEI whenever the exported video does not already
carry in-band captions (such as authored WebVTT/TTML, live transcripts, or
transcoded video that dropped SEI), so a broadcast chain, RTMP ingest, or TV
decoder downstream sees the captions it expects. The HLS playlist declares
them with `CLOSED-CAPTIONS`, and the DASH manifest with its CEA-608
accessibility descriptor.

## Plan

Decided 2026-11-23 (maintainer, `/quest-run`): ✅ the exporters write every
text format, CEA-608/708 included where the container carries it (rejected:
WebVTT for transcripts only). The text tracks themselves are
[export](/quest/m3/transcribe/export.md)'s.

Decided 2026-12-02 (maintainer, `/quest-plan`): ✅ because
[caption import](/quest/m3/transcribe/caption-import.md) now leaves A/53
caption SEI untouched in imported video, passthrough exports keep their
original in-band captions without re-injection, and this quest only injects SEI
for captions missing from the exported video bitstream (authored captions, live
transcripts, or transcoded video that dropped SEI). When injecting a
`format: "cea608"` rendition (for example, into transcoded video), pack its raw
2-byte pairs directly into `cc_data` triples without lossy cue conversion; for
text-native formats (`vtt`, `ttml`, `utf8`, `transcript`), encode from the cues
[export](/quest/m3/transcribe/export.md) converts each format to. Never
double-inject when an access unit already carries A/53 `GA94` `cc_data`.

Recommendation: write roll-up for a transcript and for `utf8`, whose text
arrives as it is spoken, and pop-on for cue formats; give the first caption
rendition CC1 and 708 service 1, and the next CC3 and service 2, in catalog
order, carrying the language in the HLS `CLOSED-CAPTIONS` entry and, for
MPEG-TS, a caption service descriptor. Pace the `cc_data` triples at the
frame rate's budget (A/53's `cc_count`), and queue text that exceeds it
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
Do this in the exporter's codec layer (`rs/moq-mux/src/codec/h264/export.rs`,
`rs/moq-mux/src/codec/h265/export.rs`), adding an SEI NAL writer (with
emulation prevention) in `rs/moq-mux/src/codec/annexb.rs` and reusing the A/53
`GA94` framing from [caption import](/quest/m3/transcribe/caption-import.md).
Matroska is left out, since its own text tracks carry the captions
([export](/quest/m3/transcribe/export.md)).

Public API: none beyond the exporters' output. Wire: none.

## Required

- [Extract CEA-608 captions as text tracks](/quest/m3/transcribe/caption-import.md) - the A/53 SEI framing and `cea608` text format this packs from
- [Export text renditions as WebVTT and SRT](/quest/m3/transcribe/export.md) - the cue conversion each text-native format goes through
