# [L] Serve LL-HLS playlists with blocking reload

## Goal

Every live `moq-hls` media playlist lists its newest parts as byte ranges of
their segments with a preload hint for the next one, strips LL-HLS query
directives from child URLs, and answers blocking reloads (`_HLS_msn`,
`_HLS_part`) as soon as that part is cut, sharing one wait per new part however
many viewers hold while rendering each response with its own forwarded query.
Safari and hls.js in `lowLatencyMode` play it with lower measured
glass-to-glass latency than classic HLS.

## Plan

See [the epic's decisions](/quest/0.22.x-later/ll-hls/README.md#plan).

- **Tags and `PART-TARGET`.** Fix `EXT-X-PART-INF:PART-TARGET` once for the
  playlist's lifetime (never changing mid-playlist, like
  `EXT-X-TARGETDURATION`), bounding the part step plus frame-boundary overshoot
  from the [per-part decode-time cut](/quest/0.22.x-later/ll-hls/parts.md).
  Because constant-rate streams cut uniform non-final parts even at low frame
  rates, non-final parts stay at or above 85% of `PART-TARGET` in steady state;
  if an irregular or variable-frame-rate sample still produces a part outside
  those bounds, list that part anyway rather than falling back to classic HLS.
  `EXT-X-SERVER-CONTROL` carries `CAN-BLOCK-RELOAD=YES` and `PART-HOLD-BACK` of
  three part targets, identical across renditions.
  `EXT-X-PART:DURATION,URI,BYTERANGE` lists each part of the segments within
  three target durations of the live edge, `INDEPENDENT=YES` on a part starting
  at a keyframe, and the open segment's parts so far (only for groups the grid
  has already placed in a segment).
  `EXT-X-PRELOAD-HINT:TYPE=PART,URI,BYTERANGE-START` names the next part's
  offset. A gap segment lists no parts. `EXT-X-RENDITION-REPORT` reports every
  other rendition the multivariant playlist lists. Ended playlists drop the
  preload hint, and `--output` recordings list no part tags.
- **Query stripping.** Strip LL-HLS directives (`_HLS_msn`, `_HLS_part`,
  `_HLS_skip`) before propagating the request's query string onto child URLs
  (`EXT-X-MAP`, segment URIs, `EXT-X-PART`, `EXT-X-PRELOAD-HINT`,
  `EXT-X-RENDITION-REPORT`), while keeping auth and application parameters such
  as `jwt=...`, so reload directives never leak into child URLs and split CDN
  cache keys.
- **Blocking reload.** Hold a request until its `_HLS_msn`/`_HLS_part` is
  listed, waking on the cut of new media (never a poll timer). Share one wait
  among held reloads for a rendition and target, but render each response
  separately so viewers with different forwarded query parameters (such as
  per-viewer auth tokens) never share rendered URLs. Follow RFC 8216bis section
  6.2.5.2: `_HLS_part` past a segment's last part means part 0 of the next,
  `_HLS_part` without `_HLS_msn` and requests beyond the advance limits answer
  `400`, a hold past three target durations answers `503`, and an ended
  playlist ignores both directives. Set `Cache-Control` so a CDN caches a
  blocking response by its full query.
- **Validation.** Play through Safari (AVPlayer) and hls.js with
  `lowLatencyMode`, confirming end-to-end playback with the open-range preload
  framing settled in `parts.md`, and record startup and glass-to-glass latency
  for classic and LL-HLS in the PR. Run Apple's `mediastreamvalidator` on a
  live playlist. Add a benchmark of held reloads swept over viewer count and
  rendition count, measuring origin requests (compared against classic HLS)
  alongside renders, wakes, and CPU per new part, with the path impaired by
  bufferbloat rather than random loss. Extend
  `rs/moq-hls/tests/integration/conformance.rs` to check the part listing
  against the served byte ranges, verify `_HLS_*` query stripping on child
  URLs, and verify isolated per-viewer query rendering across concurrent
  blocking reloads. Update `doc/bin/hls.md`.

Public API: none beyond query handling in the server. Wire: none.

## Hosts

- macos - Safari playback and `mediastreamvalidator`

## Required

- [Cut HLS segments into byte-range parts](/quest/0.22.x-later/ll-hls/parts.md) - parts to list and range-serve
