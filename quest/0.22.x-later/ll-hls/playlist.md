# [L] Serve LL-HLS playlists with blocking reload

## Goal

Every live `moq-hls` media playlist lists its newest parts as byte ranges of
their segments with a preload hint for the next one, and answers blocking
reloads (`_HLS_msn`, `_HLS_part`) as soon as that part is cut, with one wake per
new part however many viewers hold. Safari and hls.js in `lowLatencyMode` play
it with lower measured glass-to-glass latency than classic HLS.

## Plan

See [the epic's decisions](/quest/0.22.x-later/ll-hls/README.md#plan).

- **Tags.** `EXT-X-PART-INF:PART-TARGET` bounds the longest part the
  [cut](/quest/0.22.x-later/ll-hls/parts.md) can produce (its step plus the
  overshoot of cutting at a frame), so non-final, non-independent parts stay at
  least 85% of it. `EXT-X-SERVER-CONTROL` carries `CAN-BLOCK-RELOAD=YES` and
  `PART-HOLD-BACK` of three part targets, identical across renditions.
  `EXT-X-PART:DURATION,URI,BYTERANGE` lists each part of the segments within
  three target durations of the live edge, `INDEPENDENT=YES` on a part
  starting at a keyframe, and the open segment's parts so far.
  `EXT-X-PRELOAD-HINT:TYPE=PART,URI,BYTERANGE-START` names the next part's
  offset. A gap segment lists no parts. `EXT-X-RENDITION-REPORT` reports every
  other rendition the multivariant playlist lists. Ended playlists drop the
  preload hint, and `--output` recordings list no part tags.
- **Blocking reload.** Hold a request until its `_HLS_msn`/`_HLS_part` is
  listed, waking on the cut of new media (never a poll timer), and coalesce
  held requests per rendition and target so one render answers them all.
  Follow RFC 8216bis section 6.2.5.2: `_HLS_part` past a segment's last part
  means part 0 of the next, `_HLS_part` without `_HLS_msn` and requests beyond
  the advance limits answer `400`, a hold past three target durations answers
  `503`, and an ended playlist ignores both directives. Set `Cache-Control` so
  a CDN caches a blocking response by its full query.
- **Validation.** Play through Safari (AVPlayer) and hls.js with
  `lowLatencyMode`, and record startup and glass-to-glass latency for classic
  and LL-HLS in the PR. Run Apple's `mediastreamvalidator` on a live
  playlist. Add a benchmark of held reloads swept over viewer count and
  rendition count, measuring renders, wakes, and CPU per new part, with the
  path impaired by bufferbloat rather than random loss. Extend
  `rs/moq-hls/tests/integration/conformance.rs` to check the part listing
  against the served byte ranges. Update `doc/bin/hls.md`.

Public API: none beyond query handling in the server. Wire: none.

## Hosts

- macos - Safari playback and `mediastreamvalidator`

## Required

- [Cut HLS segments into byte-range parts](/quest/0.22.x-later/ll-hls/parts.md) - parts to list and range-serve
