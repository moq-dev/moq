# [L] List HLS parts as fixed time windows, cut on request

## Goal

Every HLS rendition lists its low-latency parts from group timing, all at one fixed length, and each part has its own URL that is cut from the cached MoQ groups when a player asks. Writing a playlist no longer cuts media, so the byte-range listing and its background reader go. Segments keep their true `EXTINF`, and `--output` still writes whole segments only.

Non-goals: which renditions start an encoder ([the next quest](/quest/0.23/hls-lazy-demand.md)); today's rules for placing groups into segments.

## Plan

Decided 2026-12-24 (maintainer, on [#13606](https://github.com/moq-dev/moq/pull/13606)):

- ✅ List parts at a fixed length even where the media is slightly off (rejected: exact lengths, which need every frame time and cannot hold for audio and video together).
- ✅ Store nothing twice: a part request is a time range of the segment, cut when asked.
- ✅ A pause is a gap: the playlist stops advancing. No metadata sizes to look for a marker.

### Windows

- A window is one `grid::part_step`, counted from the segment's start on wire timestamps. Those never decrease within a group, so the rule needs no frame rate, reorder depth or codec.
- The last window also takes a remainder of up to 1/16 step. Without that, each 2.002 s NTSC group leaves a 2 ms window with no frame. So a window closes when the timing passes its end by 1/16 step, or when its segment ends.
- List a closed window only if a frame time falls in it, and number parts by position in that list. A part runs to the start of the next one listed, so every frame is in exactly one part.
- `DURATION` is the step. The segment's last window states what is left of `EXTINF`. `PART-TARGET` is 17/16 step.
- The URL is `part/{generation}.{tag}.{segment}.{part}.m4s`. The preload hint names the next one, and answers 404 if the segment ends without it.
- Across a rendition replacement, keep listing the predecessor's open segment windows and preload hint until that predecessor closes.
- Answer a part whole, once a later frame or the segment's end closes it. Its groups and timestamps never change, so neither does its content. Bump `grid::RULES`.

`moq_mux::container::fmp4::Parts` stays the only cutter and cuts at those times instead of adding up sample durations. A segment is its parts back to back, through the shared cut that exists today.

### Pauses

From timing alone, a group with one frame time and no stated end past it holds nothing: list no window or segment for it, and read no payload. That covers today's marker without recognizing it. The cost is that a publisher sending one timed frame per group must state its group ends to be listed. Where the index reads media anyway (below), keep telling a marker from a frame by its decoded payload, so peers without timestamps or group ends stay listed.

### What still reads media

The group index keeps its one payload subscription where timing can't place groups: sessions without timestamps, CMAF (one wire frame may hold a whole group), and codecs with in-band parameter sets, whose keyframes show a resize. It takes the frame times from that read.

### Storage

We hold only the MoQ groups; a cut lives as long as someone is reading it. A CDN in front does keep a second copy, since players fetch parts at the live edge and whole segments when they start. Avoiding that needs byte ranges, so sizes, or `no-store` on parts, which sends every viewer to the origin. Give parts a `max-age` of the three target durations they stay listed.

### Player evidence

Measured 2026-12-24 with a throwaway LL-HLS server around ffmpeg output (H.264 640x360, AAC, 2 s groups, 500 ms windows; HTTPS for Apple's players), in runs of 17 to 60 seconds. "Clean" means no errors or stalls, and latency as steady as the control with exact lengths.

| Stream | hls.js 1.7.5 | Safari, iPhone 12 | `mediastreamvalidator` 2.0.284 |
| --- | --- | --- | --- |
| 30 fps, and AAC up to 15 ms off | clean | clean | no duration finding |
| 29.97 fps | clean | clean | no duration finding |
| 25 and 15 fps, up to 33 ms off | clean | 15 fps only: clean | no duration finding |
| B-frames | clean | clean | 535044 (MUST fix): picture times are 67 ms off the stated length |
| 1 fps, empty windows left out | clean | clean | 535044 and 541011: parts don't add up to the segment |
| 1 fps, empty windows listed | depends on the answer | depends on the answer | 641083 for a fragment without samples |

- B-frames get 535044 even when the list states each part's exact decode duration, as today's does.
- No answer for a listed empty window works everywhere. A fragment without samples freezes the iPhone, an empty body stalls hls.js for a while, and a 404 breaks both.

### Done when

- A media playlist, a blocking reload and a rendition report of an avc1 or audio rendition open no payload subscription.
- A property test over random groups (NTSC, jitter, stalls, B-frames, 1 fps, pauses with and without an end) finds every frame in one part, parts that join into the segment, and the same bytes whatever the arrival order.
- `just rs hls-conformance` and `just test hls-player` pass on part URLs.
- On `mini`, repeat the table against the real server. Ship only if hls.js and the iPhone stay clean and the validator reports no more than above.
- `doc/bin/hls.md` drops the note that a playlist request fetches segments. `rs/moq-hls/MIGRATE.md` covers the new URLs.

Public API: additive `moq_hls::export::Resource::Part`, which an embedder that authorizes by resource must handle. Breaking: `moq-mux` part cutting takes times. Wire: none.

## Related

- [VOD and range HLS playlists over an archive](https://github.com/moq-dev/moq/pull/13609) - its marker probe by frame size becomes the pause rule above
- [Keep LL-HLS predecessor parts across rendition replacements](/quest/0.22.0/hls-ll-hls-replacement-parts.md) - fixes the same replacement behavior in the current part index; fixed part windows must also keep a predecessor's open windows listed
- [Delete MPEG-DASH MPD export from moq-hls](/quest/0.23/delete-hls-dash.md) - edits the same exporter
- [Keep HLS playlists linear in the catalog](/quest/0.24/hls-master-size.md) - counts part URLs too
