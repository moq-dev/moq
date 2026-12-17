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

See [the epic's decisions](/quest/0.22.x/ll-hls/README.md#plan).

- **Tags and `PART-TARGET`.** Fix `EXT-X-PART-INF:PART-TARGET` once for the
  playlist's lifetime (never changing mid-playlist or across a `Handoff`
  reconfigure that keeps the playlist URI, matching `EXT-X-TARGETDURATION`),
  bounding the part step plus frame-boundary overshoot from the
  per-part decode-time cut (`moq_mux` `Parts`). Derive the
  frame-duration bound from the catalog's declared frame rate (or sample rate
  for audio), falling back to the first cut part's duration when absent.
  Because constant-rate streams cut uniform non-final parts even at low frame
  rates, non-final parts stay at or above 85% of `PART-TARGET` in steady state;
  if an irregular/VFR sample or a reconfigured interval still produces a part
  outside those bounds, list that part anyway rather than falling back to
  classic HLS. `EXT-X-SERVER-CONTROL` carries `CAN-BLOCK-RELOAD=YES` and
  `PART-HOLD-BACK` of three part targets, identical across renditions.
  `EXT-X-PART:DURATION,URI,BYTERANGE` lists each part of the segments within
  three target durations of the live edge (`BYTERANGE` quoted, as RFC 8216bis
  types it: AVPlayer rejects a playlist with `BYTERANGE=<len>@<offset>` bare), `INDEPENDENT=YES` on a part starting
  at a keyframe, and the open segment's parts so far (only once the grid has
  placed its group and proven `Open::whole`).
  `EXT-X-PRELOAD-HINT:TYPE=PART,URI,BYTERANGE-START` names the next part's
  offset, emitted only when the next part's segment is certain (omitted while
  the open segment is not yet `whole` or the next group is still pending grid
  placement). A gap segment lists no parts. `EXT-X-RENDITION-REPORT` reports
  only sibling renditions listed in the multivariant playlist whose live edge
  (`LAST-MSN`/`LAST-PART`) is already known, without starting media demand on
  lazy renditions. Ended playlists drop the preload hint, and `--output`
  recordings list no part tags.
- **Query stripping.** Strip LL-HLS directives (`_HLS_msn`, `_HLS_part`,
  `_HLS_skip`) before propagating the request's query string onto child URLs
  (`EXT-X-MAP`, segment URIs, `EXT-X-PART`, `EXT-X-PRELOAD-HINT`,
  `EXT-X-RENDITION-REPORT`), while keeping auth and application parameters such
  as `jwt=...`, so reload directives never leak into child URLs and split CDN
  cache keys.
- **Blocking reload and caching.** Hold a request until its
  `_HLS_msn`/`_HLS_part` is listed, waking on the cut of new media (never a
  poll timer). Share one wait among held reloads for a rendition and target,
  but render each response separately so viewers with different forwarded query
  parameters (such as per-viewer auth tokens) never share rendered URLs. Follow
  RFC 8216bis section 6.2.5.2: `_HLS_part` past a segment's last part means
  part 0 of the next, `_HLS_part` without `_HLS_msn` and requests beyond the
  advance limits answer `400`, a hold past three target durations answers
  `503`, and an ended playlist ignores both directives. Keep the origin's
  `Cache-Control: no-cache` default on playlists (blocking or not) so header-
  or cookie-authorized endpoints never expose cached hits to unauthorized
  viewers; shared caching by full query is enabled only at an edge (such as
  `moq.pro`'s Worker) that authorizes every request before serving a hit.
- **Validation.** Play through Safari (AVPlayer) and hls.js with
  `lowLatencyMode`, confirming end-to-end playback with the open-range preload
  framing `doc/bin/hls.md` documents (AVPlayer plays LL-HLS only over HTTP/2 with
  TLS, else logging `Low Latency: Server must support http2 ECN and SACK` and
  playing classic HLS, so put a TLS front such as a Cloudflare quick tunnel
  before a local export), and record startup and glass-to-glass latency
  for classic and LL-HLS in the PR for both a grid-aligned publisher and an
  off-grid-keyframe publisher (documenting the pending-group placement delay on
  off-grid streams). Run Apple's `mediastreamvalidator` on a live playlist. Add
  a benchmark of held reloads swept over viewer count and rendition count,
  measuring origin requests (compared against classic HLS) alongside renders,
  wakes, and CPU per new part, with the path impaired by bufferbloat rather
  than random loss. Extend `rs/moq-hls/tests/integration/conformance.rs` to
  check the part listing against the served byte ranges, verify `_HLS_*` query
  stripping on child URLs, verify isolated per-viewer query rendering across
  concurrent blocking reloads, and verify `EXT-X-RENDITION-REPORT` does not
  start lazy renditions. Update `doc/bin/hls.md`.

Public API: none beyond query handling in the server. Wire: none.

## Hosts

- macos - Safari playback and `mediastreamvalidator`

## Required

- [Cross-edge segment URLs](/quest/0.22.0/media-pipeline-rereview-fixes.md) - parts and preload hints share the segment URL, which must name the same bytes on every edge
